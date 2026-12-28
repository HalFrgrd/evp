//! VHS `.tape` script tokenizer + parser.
//!
//! The grammar is line-oriented and small enough that a hand-rolled parser
//! is much simpler than dragging in `nom`/`pest`. We split each non-blank
//! line into tokens (whitespace separated, with `"…"` / `'…'` / `` `…` ``
//! quoted strings and `Wait` `/…/` regex literals preserved verbatim) then
//! dispatch on the first token.

use easing_function::easings::StandardEasing;
use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use super::ast::{
    Event, KeyAction, KeySpec, ModSet, NamedKey, Script, ScrollDirection, Settings, WaitScope,
    parse_easing_name,
};
use crate::style::{Theme, WindowBarStyle, parse_hex_color};

/// Parse a complete script source.
///
/// `Source` directives are resolved relative to the current working
/// directory (since we don't know the source file's location).
pub fn parse(src: &str) -> Result<Script> {
    let mut script = Script::default();
    let mut visited = HashSet::new();
    parse_into(src, None, &mut script, &mut visited)?;
    Ok(script)
}

/// Parse a `.tape` file from disk. `Source` directives are resolved
/// relative to the file's parent directory (matching vhs's behaviour).
pub fn parse_path(path: &Path) -> Result<Script> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolving {}", path.display()))?;
    let src = std::fs::read_to_string(&canonical)
        .with_context(|| format!("reading {}", canonical.display()))?;
    let mut script = Script::default();
    let mut visited = HashSet::new();
    visited.insert(canonical.clone());
    let base = canonical.parent().map(Path::to_path_buf);
    parse_into(&src, base.as_deref(), &mut script, &mut visited)?;
    Ok(script)
}

/// Internal: append `src`'s parse result onto `script`.
fn parse_into(
    src: &str,
    base_dir: Option<&Path>,
    script: &mut Script,
    visited: &mut HashSet<PathBuf>,
) -> Result<()> {
    for (lineno, raw) in src.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        parse_line(line, script, base_dir, visited)
            .with_context(|| format!("line {}: `{}`", lineno + 1, raw))?;
    }
    Ok(())
}

fn is_wait_line(s: &str) -> bool {
    let trimmed = s.trim_start();
    trimmed.starts_with("Wait")
        && trimmed[4..].starts_with(|c: char| c.is_whitespace() || c == '+' || c == '@')
}

fn strip_comment(s: &str) -> &str {
    // Comments are `#` to end-of-line outside of quoted strings and (on `Wait`
    // lines) `/…/` regex literals.
    let allow_regex = is_wait_line(s);
    let bytes = s.as_bytes();
    let mut delim: Option<u8> = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match delim {
            Some(q) => {
                if b == b'\\' && q != b'`' {
                    escaped = true;
                } else if b == q {
                    delim = None;
                }
            }
            None => match b {
                b'"' | b'\'' | b'`' => delim = Some(b),
                b'/' if allow_regex && i > 0 && bytes[i - 1].is_ascii_whitespace() => {
                    delim = Some(b'/');
                }
                b'#' => return &s[..i],
                _ => {}
            },
        }
    }
    s
}

/// Tokenize a single line. Quoted strings and `Wait` `/…/` regex literals keep
/// their delimiters so callers can distinguish them from bare identifiers.
fn tokenize(line: &str) -> Result<Vec<String>> {
    let allow_regex = is_wait_line(line);
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if matches!(c, '"' | '\'' | '`') {
            let quote = c;
            chars.next();
            let mut s = String::from(quote);
            let mut closed = false;
            while let Some(c) = chars.next() {
                if quote != '`'
                    && c == '\\'
                    && let Some(&next) = chars.peek()
                {
                    if next == quote {
                        s.push(next);
                        chars.next();
                        continue;
                    } else if next == '\\' {
                        s.push('\\');
                        chars.next();
                        continue;
                    }
                }
                s.push(c);
                if c == quote {
                    closed = true;
                    break;
                }
            }
            if !closed {
                bail!("unterminated string literal");
            }
            out.push(s);
        } else if allow_regex && !out.is_empty() && c == '/' {
            chars.next();
            let mut s = String::from('/');
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '\\'
                    && let Some(&next) = chars.peek()
                {
                    if next == '/' {
                        s.push('/');
                        chars.next();
                        continue;
                    }
                    s.push('\\');
                    s.push(next);
                    chars.next();
                    continue;
                }
                s.push(ch);
                if ch == '/' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                bail!("unterminated Wait regex literal");
            }
            out.push(s);
        } else {
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                s.push(c);
                chars.next();
            }
            out.push(s);
        }
    }
    Ok(out)
}

fn parse_line(
    line: &str,
    script: &mut Script,
    base_dir: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
) -> Result<()> {
    let tokens = tokenize(line)?;
    if tokens.is_empty() {
        return Ok(());
    }
    let orig_head = tokens[0].as_str();
    let rest = &tokens[1..];

    let (head_str, mouse_mods) = parse_cmd_prefix(orig_head)?;
    let head = head_str.as_str();

    let (cmd_part, timeout_override) = if head.starts_with("Wait") {
        match head.split_once('@') {
            Some((cmd, dur)) => (cmd, Some(parse_duration(dur)?)),
            None => (head, None),
        }
    } else {
        (head, None)
    };

    match cmd_part {
        "Output" => {
            let path = rest
                .first()
                .map(|t| unquote(t).to_string())
                .ok_or_else(|| anyhow!("Output requires a path"))?;
            let ext = std::path::Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            match ext.as_deref() {
                Some("gif") | Some("svg") | Some("svgz") | Some("json") | Some("stats")
                | Some("raw") => {}
                Some(other) => bail!(
                    "Output `{path}` has unsupported extension `.{other}`. \
                     evp currently writes `.gif`, `.svg`, `.svgz`, `.json`, `.stats`, or `.raw` only."
                ),
                None => bail!(
                    "Output `{path}` has no extension. evp picks the renderer from the extension; \
                     use `.gif`, `.svg`, `.json`, `.stats`, or `.raw`."
                ),
            }
            script.outputs.push(path);
        }
        "Set" => apply_set(rest, &mut script.settings)?,
        "Env" => {
            let (k, v) = (
                rest.first().ok_or_else(|| anyhow!("Env KEY missing"))?,
                rest.get(1).ok_or_else(|| anyhow!("Env value missing"))?,
            );
            script
                .env
                .push((unquote(k).to_string(), unquote(v).to_string()));
        }
        "Require" => {
            for t in rest {
                script.require.push(unquote(t).to_string());
            }
        }
        "Sleep" => {
            let d = rest
                .first()
                .ok_or_else(|| anyhow!("Sleep needs a duration"))?;
            script.events.push(Event::Sleep(parse_duration(d)?));
        }
        "Hide" => script.events.push(Event::Hide),
        "Show" => script.events.push(Event::Show),
        "Resize" => {
            if rest.len() != 2 {
                bail!("Resize expects <cols> <rows>");
            }
            let cols = parse_nonzero_u16(&rest[0], "Resize cols")?;
            let rows = parse_nonzero_u16(&rest[1], "Resize rows")?;
            script.events.push(Event::Resize { cols, rows });
        }
        "FocusIn" => {
            if !rest.is_empty() {
                bail!("FocusIn does not take arguments");
            }
            script.events.push(Event::FocusIn);
        }
        "FocusOut" => {
            if !rest.is_empty() {
                bail!("FocusOut does not take arguments");
            }
            script.events.push(Event::FocusOut);
        }
        "Screenshot" => {
            let path = rest
                .first()
                .map(|t| unquote(t).to_string())
                .ok_or_else(|| anyhow!("Screenshot needs a path"))?;
            let path_lower = path.to_ascii_lowercase();
            if !path_lower.ends_with(".png")
                && !path_lower.ends_with(".svg")
                && !path_lower.ends_with(".svgz")
                && !path_lower.ends_with(".json")
                && !path_lower.ends_with(".txt")
                && !path_lower.ends_with(".ascii")
            {
                bail!(
                    "Screenshot path must end with .png, .svg, .svgz, .json, .txt, or .ascii (got `{path}`)"
                );
            }
            script.events.push(Event::Screenshot(path));
        }
        "Wait" | "Wait+Line" | "Wait+Screen" => {
            let mut event = parse_wait(rest, &script.settings)?;
            if cmd_part == "Wait+Screen"
                && let Event::Wait { scope: s, .. } = &mut event
            {
                *s = WaitScope::Screen;
            } else if cmd_part == "Wait+Line"
                && let Event::Wait { scope: s, .. } = &mut event
            {
                *s = WaitScope::Line;
            }
            if let Some(to) = timeout_override
                && let Event::Wait { timeout: t, .. } = &mut event
            {
                *t = to;
            }
            script.events.push(event);
        }
        h if h.starts_with("Wait") => {
            bail!("unknown command `{head}`");
        }
        "Source" => {
            let raw = rest
                .first()
                .ok_or_else(|| anyhow!("Source requires a path"))?;
            let rel = unquote(raw);
            let resolved = match base_dir {
                Some(d) => d.join(rel),
                None => PathBuf::from(rel),
            };
            let canonical = resolved
                .canonicalize()
                .with_context(|| format!("resolving Source `{rel}`"))?;
            if !visited.insert(canonical.clone()) {
                bail!("Source cycle detected including `{}`", canonical.display());
            }
            let inner = std::fs::read_to_string(&canonical)
                .with_context(|| format!("reading {}", canonical.display()))?;
            let inner_base = canonical.parent().map(Path::to_path_buf);
            let res = parse_into(&inner, inner_base.as_deref(), script, visited);
            visited.remove(&canonical);
            res?;
        }
        "Copy" => {
            if rest.is_empty() {
                bail!("Copy requires at least one quoted string");
            }
            let mut text = String::new();
            for (idx, token) in rest.iter().enumerate() {
                if idx > 0 {
                    text.push(' ');
                }
                text.push_str(unquote_required(token)?);
            }
            script.events.push(Event::Copy(text));
        }
        "Paste" => script.events.push(Event::Paste),
        "Press" => script
            .events
            .push(parse_explicit_key_action(rest, KeyAction::Press)?),
        "Release" => script
            .events
            .push(parse_explicit_key_action(rest, KeyAction::Release)?),
        h if h == "Type" || h.starts_with("Type@") => {
            let delay = parse_at_duration(h, "Type", script.settings.typing_speed)?;
            if rest.is_empty() {
                bail!("Type requires at least one string");
            }
            let text = rest
                .iter()
                .map(|s| unquote(s))
                .collect::<Vec<_>>()
                .join(" ");
            script.events.push(Event::Type { text, delay });
        }
        h if h == "Click" || h.starts_with("Click@") => {
            let delay = parse_at_duration(h, "Click", script.settings.typing_speed)?;
            let (col, row) = parse_coords(rest)?;
            script.events.push(Event::Click {
                col,
                row,
                mods: mouse_mods,
                delay,
            });
        }
        h if h == "RightClick" || h.starts_with("RightClick@") => {
            let delay = parse_at_duration(h, "RightClick", script.settings.typing_speed)?;
            let (col, row) = parse_coords(rest)?;
            script.events.push(Event::RightClick {
                col,
                row,
                mods: mouse_mods,
                delay,
            });
        }
        h if h == "DoubleClick" || h.starts_with("DoubleClick@") => {
            let delay = parse_at_duration(h, "DoubleClick", script.settings.typing_speed)?;
            let (col, row) = parse_coords(rest)?;
            script.events.push(Event::DoubleClick {
                col,
                row,
                mods: mouse_mods,
                delay,
            });
        }
        h if h == "MouseDrag" || h.starts_with("MouseDrag@") => {
            let (delay, easing) = parse_mouse_config(h, "MouseDrag", script.settings.typing_speed)?;
            let coords = parse_multi_coords(rest)?;
            script.events.push(Event::MouseDrag {
                coords,
                mods: mouse_mods,
                delay,
                easing,
            });
        }
        h if h == "MouseMove" || h.starts_with("MouseMove@") => {
            let (delay, easing) = parse_mouse_config(h, "MouseMove", script.settings.typing_speed)?;
            let coords = parse_multi_coords(rest)?;
            script.events.push(Event::MouseMove {
                coords,
                mods: mouse_mods,
                delay,
                easing,
            });
        }
        h if h == "MouseScroll" || h.starts_with("MouseScroll@") => {
            let delay = parse_at_duration(h, "MouseScroll", script.settings.typing_speed)?;
            let (col, row, direction) = parse_scroll(rest)?;
            script.events.push(Event::MouseScroll {
                col,
                row,
                direction,
                mods: mouse_mods,
                delay,
            });
        }
        _ => script.events.push(parse_key_event(head, rest)?),
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Super,
}

/// Shared modifier parser for both keyboard specs (`Cmd+c`) and mouse commands
/// (`Option+Click`).
fn parse_modifier_token(token: &str) -> Option<Modifier> {
    if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
        Some(Modifier::Ctrl)
    } else if token.eq_ignore_ascii_case("alt") || token.eq_ignore_ascii_case("option") {
        Some(Modifier::Alt)
    } else if token.eq_ignore_ascii_case("shift") {
        Some(Modifier::Shift)
    } else if token.eq_ignore_ascii_case("super")
        || token.eq_ignore_ascii_case("command")
        || token.eq_ignore_ascii_case("cmd")
        || token.eq_ignore_ascii_case("gui")
        || token.eq_ignore_ascii_case("windows")
        || token.eq_ignore_ascii_case("win")
        || token.eq_ignore_ascii_case("meta")
        || token.eq_ignore_ascii_case("hyper")
    {
        Some(Modifier::Super)
    } else {
        None
    }
}

fn apply_modifier(mods: &mut ModSet, m: Modifier) {
    match m {
        Modifier::Ctrl => mods.ctrl = true,
        Modifier::Alt => mods.alt = true,
        Modifier::Shift => mods.shift = true,
        Modifier::Super => mods.super_key = true,
    }
}

fn parse_cmd_prefix(head: &str) -> Result<(String, ModSet)> {
    if !head.contains('+') {
        return Ok((head.to_string(), ModSet::default()));
    }
    let parts: Vec<&str> = head.split('+').collect();
    let cmd_candidate = (*parts.last().unwrap()).to_string();

    let is_mouse_cmd = cmd_candidate == "Click"
        || cmd_candidate.starts_with("Click@")
        || cmd_candidate == "RightClick"
        || cmd_candidate.starts_with("RightClick@")
        || cmd_candidate == "DoubleClick"
        || cmd_candidate.starts_with("DoubleClick@")
        || cmd_candidate == "MouseDrag"
        || cmd_candidate.starts_with("MouseDrag@")
        || cmd_candidate == "MouseMove"
        || cmd_candidate.starts_with("MouseMove@")
        || cmd_candidate == "MouseScroll"
        || cmd_candidate.starts_with("MouseScroll@");

    if !is_mouse_cmd {
        return Ok((head.to_string(), ModSet::default()));
    }

    let mut mods = ModSet::default();
    for &modifier in &parts[..parts.len() - 1] {
        let Some(parsed) = parse_modifier_token(modifier) else {
            bail!("unknown modifier `{modifier}` in `{head}`");
        };
        apply_modifier(&mut mods, parsed);
    }
    Ok((cmd_candidate, mods))
}

fn parse_coords(rest: &[String]) -> Result<(u16, u16)> {
    if rest.len() < 2 {
        bail!("Mouse coordinates expect <col> <row>");
    }
    let col = rest[0]
        .parse::<u16>()
        .map_err(|_| anyhow!("Invalid column coordinate `{}`", rest[0]))?;
    let row = rest[1]
        .parse::<u16>()
        .map_err(|_| anyhow!("Invalid row coordinate `{}`", rest[1]))?;
    Ok((col, row))
}

fn parse_multi_coords(rest: &[String]) -> Result<Vec<(u16, u16)>> {
    if rest.len() < 4 || !rest.len().is_multiple_of(2) {
        bail!(
            "Mouse drag/move expects an even number of coordinates (at least 4, e.g. <x1> <y1> <x2> <y2> ...)"
        );
    }
    let mut coords = Vec::with_capacity(rest.len() / 2);
    for chunk in rest.as_chunks::<2>().0 {
        let x = chunk[0]
            .parse::<u16>()
            .map_err(|_| anyhow!("Invalid coordinate `{}`", chunk[0]))?;
        let y = chunk[1]
            .parse::<u16>()
            .map_err(|_| anyhow!("Invalid coordinate `{}`", chunk[1]))?;
        coords.push((x, y));
    }
    Ok(coords)
}

fn parse_scroll(rest: &[String]) -> Result<(u16, u16, ScrollDirection)> {
    if rest.len() < 3 {
        bail!("MouseScroll expects <col> <row> <Up|Down>");
    }
    let col = rest[0]
        .parse::<u16>()
        .map_err(|_| anyhow!("Invalid column `{}`", rest[0]))?;
    let row = rest[1]
        .parse::<u16>()
        .map_err(|_| anyhow!("Invalid row `{}`", rest[1]))?;
    let dir_str = rest[2].as_str();
    let direction = match dir_str.to_ascii_lowercase().as_str() {
        "up" => ScrollDirection::Up,
        "down" => ScrollDirection::Down,
        _ => bail!("Scroll direction must be Up or Down, got `{dir_str}`"),
    };
    Ok((col, row, direction))
}

// ---------------------------------------------------------------------------
// Set
// ---------------------------------------------------------------------------

fn parse_positive_f32(raw: &str, key: &str) -> Result<f32> {
    let val: f32 = raw
        .parse()
        .with_context(|| format!("invalid Set {key} value `{raw}`"))?;
    if !val.is_finite() || val <= 0.0 {
        bail!("Set {key} must be a positive finite number (got `{raw}`)");
    }
    Ok(val)
}

fn parse_nonzero_u16(raw: &str, key: &str) -> Result<u16> {
    let val: u16 = raw
        .parse()
        .with_context(|| format!("invalid Set {key} value `{raw}`"))?;
    if val == 0 {
        bail!("Set {key} must be >= 1");
    }
    Ok(val)
}

fn apply_set(rest: &[String], s: &mut Settings) -> Result<()> {
    let key = rest
        .first()
        .ok_or_else(|| anyhow!("Set requires a key"))?
        .as_str();
    match key {
        "Shell" => s.shell = Some(set_value(rest, key)?),
        "FontFamily" | "Font" => s.font_family = Some(set_value(rest, key)?),
        "FontSize" => s.font_size = parse_positive_f32(&set_scalar_strict(rest, key)?, key)?,
        "Width" => s.width = Some(set_scalar_strict(rest, key)?.parse()?),
        "Height" => s.height = Some(set_scalar_strict(rest, key)?.parse()?),
        "Cols" | "Columns" => {
            s.cols = Some(parse_nonzero_u16(&set_scalar_strict(rest, key)?, key)?)
        }
        "Rows" => s.rows = Some(parse_nonzero_u16(&set_scalar_strict(rest, key)?, key)?),
        "Padding" => s.padding = set_scalar_strict(rest, key)?.parse()?,
        "Margin" => s.margin = set_scalar_strict(rest, key)?.parse()?,
        "MarginFill" => s.margin_fill = parse_hex_color(&set_scalar_strict(rest, key)?)?,
        "WindowBar" => s.window_bar = WindowBarStyle::parse(&set_scalar_strict(rest, key)?)?,
        "WindowBarSize" => s.window_bar_size = set_scalar_strict(rest, key)?.parse()?,
        "WindowBarTitle" => s.window_bar_title = Some(set_value(rest, key)?),
        "WindowBarFontFamily" => s.window_bar_font_family = Some(set_value(rest, key)?),
        "WindowBarFontSize" => {
            s.window_bar_font_size = Some(parse_positive_f32(&set_scalar_strict(rest, key)?, key)?);
        }
        "BorderRadius" => s.border_radius = set_scalar_strict(rest, key)?.parse()?,
        "WindowShadow" => s.window_shadow = set_scalar_strict(rest, key)?.parse()?,
        "LineHeight" => s.line_height = parse_positive_f32(&set_scalar_strict(rest, key)?, key)?,
        "Framerate" | "FrameRate" | "FPS" => {
            let fps: u32 = set_scalar_strict(rest, key)?.parse()?;
            if fps == 0 {
                bail!("Set {key} must be >= 1");
            }
            s.framerate = fps;
        }
        "PlaybackSpeed" => {
            s.playback_speed = parse_positive_f32(&set_scalar_strict(rest, key)?, key)?;
        }
        "TypingSpeed" => s.typing_speed = parse_duration(&set_scalar_strict(rest, key)?)?,
        "WaitTimeout" => s.wait_timeout = parse_duration(&set_scalar_strict(rest, key)?)?,
        "WaitPattern" => {
            let pat = set_value(rest, key)?;
            Regex::new(&pat).with_context(|| format!("invalid Set WaitPattern regex `{pat}`"))?;
            s.wait_pattern = pat;
        }
        "Theme" => s.theme = Theme::from_spec(&set_value(rest, key)?)?,
        "LetterSpacing" => {
            let ls: f32 = set_scalar_strict(rest, key)?.parse()?;
            if !ls.is_finite() {
                bail!("Set LetterSpacing must be finite");
            }
            s.letter_spacing = ls;
        }
        "CursorBlink" => s.cursor_blink = set_scalar_strict(rest, key)?.parse()?,
        "LoopOffset" => bail!(unsupported_set_msg("LoopOffset")),
        other => bail!("unknown Set key: {other}"),
    }
    Ok(())
}

fn unsupported_set_msg(key: &str) -> String {
    format!(
        "`Set {key}` is a VHS feature that evp does not implement yet. \
         Remove the directive or run the tape with vhs instead."
    )
}

fn set_scalar_strict(rest: &[String], key: &str) -> Result<String> {
    if rest.len() < 2 {
        bail!("Set {key} requires a value");
    }
    if rest.len() > 2 {
        let extras = rest[2..].join(" ");
        bail!("Set {key} does not accept extra tokens: `{extras}`");
    }
    Ok(unquote(&rest[1]).to_string())
}

fn set_value(rest: &[String], key: &str) -> Result<String> {
    if rest.len() < 2 {
        bail!("Set {key} requires a value");
    }
    if rest.len() == 2 {
        return Ok(unquote(&rest[1]).to_string());
    }
    Ok(rest[1..].join(" "))
}

// ---------------------------------------------------------------------------
// Wait
// ---------------------------------------------------------------------------

fn parse_wait(tokens: &[String], settings: &Settings) -> Result<Event> {
    let scope = WaitScope::Line;
    let mut timeout = settings.wait_timeout;
    let mut pattern = settings.wait_pattern.clone();

    for tok in tokens {
        let t = tok.as_str();
        if let Some(d) = t.strip_prefix('@') {
            timeout = parse_duration(d)?;
        } else if t.starts_with('/') && t.ends_with('/') && t.len() >= 2 {
            pattern = t[1..t.len() - 1].to_string();
        } else {
            bail!("unexpected token in Wait: `{t}`");
        }
    }

    Regex::new(&pattern).with_context(|| format!("invalid Wait regex `{pattern}`"))?;

    Ok(Event::Wait {
        scope,
        timeout,
        pattern,
    })
}

// ---------------------------------------------------------------------------
// Key event parsing (`Enter`, `Ctrl+C`, `Down@50ms 5`, …)
// ---------------------------------------------------------------------------

fn parse_key_event(head: &str, rest: &[String]) -> Result<Event> {
    let (name_part, delay) = match head.split_once('@') {
        Some((name, dur)) => (name, parse_duration(dur)?),
        None => (head, Duration::ZERO),
    };
    let key = parse_key_spec(name_part)?;

    if rest.len() > 1 {
        bail!("unexpected extra tokens after key event `{head}`");
    }
    let count = match rest.first() {
        Some(t) => t
            .parse::<u32>()
            .with_context(|| format!("invalid repeat count `{t}`"))?,
        None => 1,
    };
    Ok(Event::Key {
        key,
        action: KeyAction::Press,
        count,
        delay,
    })
}

/// Parse `Ctrl+Shift+Tab` / `Alt+x` / `Cmd+c` / `Enter` into a [`KeySpec`].
fn parse_key_spec(s: &str) -> Result<KeySpec> {
    let parts: Vec<&str> = s.split('+').collect();
    let mut mods = ModSet::default();

    for &prefix in &parts[..parts.len() - 1] {
        let Some(m) = parse_modifier_token(prefix) else {
            bail!("unknown modifier `{prefix}` in `{s}`");
        };
        apply_modifier(&mut mods, m);
    }

    let last = *parts.last().unwrap();
    if let Some(m) = parse_modifier_token(last) {
        let key = match m {
            Modifier::Ctrl => NamedKey::Control,
            Modifier::Alt => NamedKey::Alt,
            Modifier::Shift => NamedKey::Shift,
            Modifier::Super => NamedKey::Super,
        };
        return Ok(KeySpec { key, mods });
    }

    let key = if let Some(named_key) = parse_named_key(last) {
        named_key
    } else {
        let mut chars = last.chars();
        let c = chars.next().ok_or_else(|| anyhow!("empty key in `{s}`"))?;
        if chars.next().is_some() {
            bail!("unknown key name `{last}`");
        }
        NamedKey::Char(c)
    };
    Ok(KeySpec { key, mods })
}

fn parse_named_key(last: &str) -> Option<NamedKey> {
    if last.eq_ignore_ascii_case("enter") || last.eq_ignore_ascii_case("return") {
        Some(NamedKey::Enter)
    } else if last.eq_ignore_ascii_case("escape") || last.eq_ignore_ascii_case("esc") {
        Some(NamedKey::Escape)
    } else if last.eq_ignore_ascii_case("tab") {
        Some(NamedKey::Tab)
    } else if last.eq_ignore_ascii_case("backspace") {
        Some(NamedKey::Backspace)
    } else if last.eq_ignore_ascii_case("delete") {
        Some(NamedKey::Delete)
    } else if last.eq_ignore_ascii_case("insert") {
        Some(NamedKey::Insert)
    } else if last.eq_ignore_ascii_case("space") {
        Some(NamedKey::Space)
    } else if last.eq_ignore_ascii_case("up") {
        Some(NamedKey::Up)
    } else if last.eq_ignore_ascii_case("down") {
        Some(NamedKey::Down)
    } else if last.eq_ignore_ascii_case("left") {
        Some(NamedKey::Left)
    } else if last.eq_ignore_ascii_case("right") {
        Some(NamedKey::Right)
    } else if last.eq_ignore_ascii_case("pageup") {
        Some(NamedKey::PageUp)
    } else if last.eq_ignore_ascii_case("pagedown") {
        Some(NamedKey::PageDown)
    } else if last.eq_ignore_ascii_case("home") {
        Some(NamedKey::Home)
    } else if last.eq_ignore_ascii_case("end") {
        Some(NamedKey::End)
    } else if last.eq_ignore_ascii_case("f1") {
        Some(NamedKey::F1)
    } else if last.eq_ignore_ascii_case("f2") {
        Some(NamedKey::F2)
    } else if last.eq_ignore_ascii_case("f3") {
        Some(NamedKey::F3)
    } else if last.eq_ignore_ascii_case("f4") {
        Some(NamedKey::F4)
    } else if last.eq_ignore_ascii_case("f5") {
        Some(NamedKey::F5)
    } else if last.eq_ignore_ascii_case("f6") {
        Some(NamedKey::F6)
    } else if last.eq_ignore_ascii_case("f7") {
        Some(NamedKey::F7)
    } else if last.eq_ignore_ascii_case("f8") {
        Some(NamedKey::F8)
    } else if last.eq_ignore_ascii_case("f9") {
        Some(NamedKey::F9)
    } else if last.eq_ignore_ascii_case("f10") {
        Some(NamedKey::F10)
    } else if last.eq_ignore_ascii_case("f11") {
        Some(NamedKey::F11)
    } else if last.eq_ignore_ascii_case("f12") {
        Some(NamedKey::F12)
    } else if last.eq_ignore_ascii_case("scrollup") {
        Some(NamedKey::ScrollUp)
    } else if last.eq_ignore_ascii_case("scrolldown") {
        Some(NamedKey::ScrollDown)
    } else {
        parse_modifier_token(last).map(|m| match m {
            Modifier::Ctrl => NamedKey::Control,
            Modifier::Alt => NamedKey::Alt,
            Modifier::Shift => NamedKey::Shift,
            Modifier::Super => NamedKey::Super,
        })
    }
}

fn parse_explicit_key_action(tokens: &[String], action: KeyAction) -> Result<Event> {
    let head = tokens
        .first()
        .ok_or_else(|| anyhow!("{action:?} requires a key spec"))?;
    let head = unquote(head);
    let (name_part, delay) = match head.split_once('@') {
        Some((name, dur)) => (name, parse_duration(dur)?),
        None => (head, Duration::ZERO),
    };
    let key = parse_key_spec(name_part)?;
    let count = match tokens.get(1) {
        Some(t) => t
            .parse::<u32>()
            .with_context(|| format!("invalid repeat count `{t}`"))?,
        None => 1,
    };
    if tokens.len() > 2 {
        bail!("unexpected extra tokens after key action");
    }
    Ok(Event::Key {
        key,
        action,
        count,
        delay,
    })
}

fn parse_easing(name: &str) -> Result<StandardEasing> {
    parse_easing_name(name).ok_or_else(|| anyhow!("unsupported easing function: {name}"))
}

fn parse_mouse_config(
    head: &str,
    prefix: &str,
    default_delay: Duration,
) -> Result<(Duration, Option<StandardEasing>)> {
    let parts = head
        .strip_prefix(prefix)
        .and_then(|s| s.strip_prefix('@'))
        .unwrap_or("");
    if parts.is_empty() {
        return Ok((default_delay, None));
    }

    let sub_parts: Vec<&str> = parts.split('@').collect();
    match sub_parts.len() {
        1 => {
            let token = sub_parts[0];
            if let Ok(easing) = parse_easing(token) {
                Ok((default_delay, Some(easing)))
            } else {
                let delay = parse_duration(token)?;
                Ok((delay, None))
            }
        }
        2 => {
            let delay = parse_duration(sub_parts[0])?;
            let easing = parse_easing(sub_parts[1])?;
            Ok((delay, Some(easing)))
        }
        _ => bail!("Invalid mouse configuration syntax on {prefix}: {head}"),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn parse_at_duration(head: &str, prefix: &str, default: Duration) -> Result<Duration> {
    match head.strip_prefix(prefix).and_then(|s| s.strip_prefix('@')) {
        Some(d) => parse_duration(d),
        None => Ok(default),
    }
}

/// Parse vhs durations: `1s`, `500ms`, `2m`, `0.5s`. Bare numbers are seconds.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num_str, unit) = if let Some(rest) = s.strip_suffix("ms") {
        (rest, "ms")
    } else if let Some(rest) = s.strip_suffix('s') {
        (rest, "s")
    } else if let Some(rest) = s.strip_suffix('m') {
        (rest, "m")
    } else {
        (s, "s")
    };
    let n: f64 = num_str
        .parse()
        .with_context(|| format!("invalid duration `{s}`"))?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "s" => n,
        "m" => n * 60.0,
        _ => unreachable!(),
    };
    if !secs.is_finite() || secs < 0.0 {
        bail!("duration must be a non-negative finite value (got `{s}`)");
    }
    Duration::try_from_secs_f64(secs).with_context(|| format!("duration out of range `{s}`"))
}

/// Strip surrounding quotes if present (no escape processing).
fn unquote(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = *bytes.last().unwrap();
        if first == last && matches!(first, b'"' | b'\'' | b'`') {
            return &s[1..s.len() - 1];
        }
    }
    s
}

fn unquote_required(s: &str) -> Result<&str> {
    let bytes = s.as_bytes();
    if bytes.len() < 2
        || bytes[0] != *bytes.last().unwrap()
        || !matches!(bytes[0], b'"' | b'\'' | b'`')
    {
        bail!("expected quoted string, got `{s}`");
    }
    Ok(&s[1..s.len() - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_parses_without_quotes() {
        let src = r#"
            Output out.gif
            Type something "other" and finally
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 1);
        match &s.events[0] {
            Event::Type { text, .. } => {
                assert_eq!(text, "something other and finally");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parses_basic_script() {
        let src = r#"
            # leading comment
            Output out.gif
            Set FontSize 18
            Set TypingSpeed 30ms
            Type "hello"
            Sleep 500ms
            Enter
            Ctrl+C
            Down@20ms 5
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.outputs, vec!["out.gif"]);
        assert_eq!(s.settings.font_size, 18.0);
        assert_eq!(s.events.len(), 5);
        match &s.events[0] {
            Event::Type { text, delay } => {
                assert_eq!(text, "hello");
                assert_eq!(*delay, Duration::from_millis(30));
            }
            _ => panic!(),
        }
        match &s.events[3] {
            Event::Key { key, .. } => {
                assert!(key.mods.ctrl);
                assert_eq!(key.key, NamedKey::Char('C'));
            }
            _ => panic!(),
        }
        match &s.events[4] {
            Event::Key {
                key, count, delay, ..
            } => {
                assert_eq!(key.key, NamedKey::Down);
                assert_eq!(*count, 5);
                assert_eq!(*delay, Duration::from_millis(20));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parses_key_aliases_modifier_only_and_actions() {
        let src = r#"
            Output out.gif
            Shift+Enter
            Super+Right
            Command+v
            Cmd+c
            Option+x
            F10
            Gui+enter
            Hyper+k
            Ctrl
            Alt
            Press k
            Release h
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 12);

        assert!(matches!(
            &s.events[0],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Enter,
                    mods: ModSet { shift: true, .. }
                },
                action: KeyAction::Press,
                ..
            }
        ));
        assert!(matches!(
            &s.events[1],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Right,
                    mods: ModSet {
                        super_key: true,
                        ..
                    }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[2],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Char('v'),
                    mods: ModSet {
                        super_key: true,
                        ..
                    }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[3],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Char('c'),
                    mods: ModSet {
                        super_key: true,
                        ..
                    }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[4],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Char('x'),
                    mods: ModSet { alt: true, .. }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[5],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::F10,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[8],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Control,
                    mods: ModSet { ctrl: false, .. }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[9],
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Alt,
                    mods: ModSet { alt: false, .. }
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[10],
            Event::Key {
                action: KeyAction::Press,
                key: KeySpec {
                    key: NamedKey::Char('k'),
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            &s.events[11],
            Event::Key {
                action: KeyAction::Release,
                key: KeySpec {
                    key: NamedKey::Char('h'),
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_modifiers_and_zero_framerate_and_negative_sleep() {
        assert!(parse("Output out.gif\nCtlr+c\n").is_err());
        assert!(parse("Output out.gif\nShfit+Click 10 20\n").is_err());
        assert!(parse("Output out.gif\nCtrl+a+b\n").is_err());
        assert!(parse("Output out.gif\nSet Framerate 0\n").is_err());
        assert!(parse("Output out.gif\nSet FontSize 0\n").is_err());
        assert!(parse("Output out.gif\nSleep -1s\n").is_err());
        assert!(parse("Output out.gif\nWait /[unclosed/\n").is_err());
    }

    #[test]
    fn wait_preserves_hash_multiple_spaces_and_quotes_in_regex() {
        let s = parse("Output out.gif\nWait /root#   say 'hi'/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait { pattern, .. } if pattern == "root#   say 'hi'"
        ));
    }

    #[test]
    fn source_inlines_another_tape_relative_to_file() {
        let dir = tempdir();
        std::fs::create_dir(dir.join("helpers")).unwrap();
        std::fs::write(
            dir.join("helpers/inner.tape"),
            "Type \"hello\"\nSleep 100ms\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("main.tape"),
            "Output out.gif\nSource helpers/inner.tape\nEnter\n",
        )
        .unwrap();

        let s = parse_path(&dir.join("main.tape")).unwrap();
        assert_eq!(s.outputs, vec!["out.gif"]);
        assert_eq!(s.events.len(), 3);
        assert!(matches!(&s.events[0], Event::Type { text, .. } if text == "hello"));
        assert!(matches!(&s.events[1], Event::Sleep(_)));
        assert!(matches!(&s.events[2], Event::Key { .. }));
    }

    #[test]
    fn source_cycle_is_rejected() {
        let dir = tempdir();
        std::fs::write(dir.join("a.tape"), "Source b.tape\n").unwrap();
        std::fs::write(dir.join("b.tape"), "Source a.tape\n").unwrap();
        let err = parse_path(&dir.join("a.tape")).unwrap_err();
        assert!(
            format!("{err:#}").contains("cycle"),
            "expected cycle error, got: {err:#}"
        );
    }

    #[test]
    fn unsupported_set_keys_bail() {
        let key = "LoopOffset";
        let src = format!("Output out.gif\nSet {key} something\n");
        let err = parse(&src).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(key) && msg.contains("VHS feature"),
            "expected `{key}` to bail with parity error, got: {msg}"
        );
    }

    #[test]
    fn set_shell_preserves_arguments_without_quotes() {
        let s = parse("Output out.gif\nSet Shell bash --norc\n").unwrap();
        assert_eq!(s.settings.shell.as_deref(), Some("bash --norc"));
    }

    #[test]
    fn set_font_family_supports_multi_word_values() {
        let unquoted = parse("Output out.gif\nSet FontFamily JetBrains Mono\n").unwrap();
        assert_eq!(
            unquoted.settings.font_family.as_deref(),
            Some("JetBrains Mono")
        );

        let quoted = parse("Output out.gif\nSet Font \"Fira Code\"\n").unwrap();
        assert_eq!(quoted.settings.font_family.as_deref(), Some("Fira Code"));
    }

    #[test]
    fn set_wait_pattern_supports_multi_word_values() {
        let s = parse("Output out.gif\nSet WaitPattern ready for input$\n").unwrap();
        assert_eq!(s.settings.wait_pattern, "ready for input$");
    }

    #[test]
    fn strict_scalar_set_values_reject_extra_tokens() {
        let width_err = parse("Output out.gif\nSet Width 900 extra\n").unwrap_err();
        assert!(
            format!("{width_err:#}").contains("does not accept extra tokens"),
            "expected strict scalar Set error for Width"
        );

        let bar_err = parse("Output out.gif\nSet WindowBar Rings extra\n").unwrap_err();
        assert!(
            format!("{bar_err:#}").contains("does not accept extra tokens"),
            "expected strict scalar Set error for WindowBar"
        );
    }

    #[test]
    fn copy_paste_parse() {
        let script = parse("Output out.gif\nCopy \"hello\"\nPaste\n").unwrap();
        assert!(matches!(&script.events[0], Event::Copy(text) if text == "hello"));
        assert!(matches!(&script.events[1], Event::Paste));
    }

    #[test]
    fn multiple_outputs_parse() {
        let script = parse("Output a.gif\nOutput b.svg\nOutput c.json\nOutput d.svgz\n").unwrap();
        assert_eq!(script.outputs, vec!["a.gif", "b.svg", "c.json", "d.svgz"]);
    }

    #[test]
    fn unsupported_output_extensions_bail() {
        for ext in ["mp4", "webm", "txt", "ascii", "png"] {
            let err = parse(&format!("Output out.{ext}\n")).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(ext), "expected `.{ext}` to bail, got: {msg}");
        }
    }

    #[test]
    fn screenshot_parses() {
        let s = parse("Output out.gif\nScreenshot shot.png\n").unwrap();
        assert!(matches!(&s.events[0], Event::Screenshot(p) if p == "shot.png"));
        let s = parse("Output out.gif\nScreenshot shot.svg\n").unwrap();
        assert!(matches!(&s.events[0], Event::Screenshot(p) if p == "shot.svg"));
        let s = parse("Output out.gif\nScreenshot shot.svgz\n").unwrap();
        assert!(matches!(&s.events[0], Event::Screenshot(p) if p == "shot.svgz"));
        let s = parse("Output out.gif\nScreenshot shot.json\n").unwrap();
        assert!(matches!(&s.events[0], Event::Screenshot(p) if p == "shot.json"));
    }

    #[test]
    fn wait_suffixes_and_timeouts_parse() {
        let s = parse("Output out.gif\nWait+Screen /regex/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Screen,
                timeout,
                pattern
            } if pattern == "regex" && *timeout == Duration::from_secs(15)
        ));

        let s = parse("Output out.gif\nWait+Line /regex/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Line,
                timeout,
                pattern
            } if pattern == "regex" && *timeout == Duration::from_secs(15)
        ));

        let s = parse("Output out.gif\nWait@10ms /regex/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Line,
                timeout,
                pattern
            } if pattern == "regex" && *timeout == Duration::from_millis(10)
        ));

        let s = parse("Output out.gif\nWait+Line@10ms /regex/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Line,
                timeout,
                pattern
            } if pattern == "regex" && *timeout == Duration::from_millis(10)
        ));

        let s = parse("Output out.gif\nWait+Screen@10ms /regex/\n").unwrap();
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Screen,
                timeout,
                pattern
            } if pattern == "regex" && *timeout == Duration::from_millis(10)
        ));

        let s = parse("Output out.gif\nWait+Screen /evp: evp finished/\n").unwrap();
        assert_eq!(s.events.len(), 1);
        assert!(matches!(
            &s.events[0],
            Event::Wait {
                scope: WaitScope::Screen,
                pattern,
                ..
            } if pattern == "evp: evp finished"
        ));

        let err = parse("Output out.gif\nWait+Invalid /regex/\n").unwrap_err();
        assert!(format!("{err:#}").contains("unknown command `Wait+Invalid`"));
    }

    #[test]
    fn theme_json_parses() {
        let s = parse(
            "Output out.gif\nSet Theme { \"name\": \"Whimsy\", \"background\": \"#29283b\", \"foreground\": \"#b3b0d6\" }\n",
        )
        .unwrap();
        assert_eq!(s.settings.theme.name.as_deref(), Some("Whimsy"));
        assert_eq!(s.settings.theme.background, "#29283b");
    }

    #[test]
    fn theme_preset_parses() {
        let s = parse("Output out.gif\nSet Theme \"Whimsy\"\n").unwrap();
        assert_eq!(s.settings.theme.name.as_deref(), Some("Whimsy"));
    }

    fn tempdir() -> PathBuf {
        let base = std::env::temp_dir();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        for attempt in 0u32..1000 {
            let mut p = base.clone();
            p.push(format!(
                "evp-parser-test-{}-{}-{}",
                std::process::id(),
                stamp,
                attempt
            ));
            match std::fs::create_dir(&p) {
                Ok(()) => return p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("failed to create temp dir {}: {e}", p.display()),
            }
        }

        panic!("failed to create unique temp dir after 1000 attempts")
    }

    #[test]
    fn test_mouse_input_script_parsing() {
        let src = r#"
            Output out.gif
            Click 10 20
            Click@100ms 30 40
            RightClick 15 25
            DoubleClick 5 5
            MouseDrag 10 10 20 20
            MouseMove 30 30 40 40
            MouseScroll 50 60 Up
            MouseScroll@50ms 70 80 Down
            Shift+Click 11 22
            Ctrl+Option+MouseDrag 10 20 30 40
            Cmd+MouseScroll 12 34 Down
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 11);

        assert!(matches!(
            &s.events[0],
            Event::Click { col: 10, row: 20, mods, delay } if *delay == Duration::from_millis(50) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[1],
            Event::Click { col: 30, row: 40, mods, delay } if *delay == Duration::from_millis(100) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[2],
            Event::RightClick { col: 15, row: 25, mods, delay } if *delay == Duration::from_millis(50) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[3],
            Event::DoubleClick { col: 5, row: 5, mods, delay } if *delay == Duration::from_millis(50) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[4],
            Event::MouseDrag { coords, mods, delay, easing: None } if *delay == Duration::from_millis(50) && *mods == ModSet::default() && coords == &vec![(10, 10), (20, 20)]
        ));
        assert!(matches!(
            &s.events[5],
            Event::MouseMove { coords, mods, delay, easing: None } if *delay == Duration::from_millis(50) && *mods == ModSet::default() && coords == &vec![(30, 30), (40, 40)]
        ));
        assert!(matches!(
            &s.events[6],
            Event::MouseScroll { col: 50, row: 60, direction: ScrollDirection::Up, mods, delay } if *delay == Duration::from_millis(50) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[7],
            Event::MouseScroll { col: 70, row: 80, direction: ScrollDirection::Down, mods, delay } if *delay == Duration::from_millis(50) && *mods == ModSet::default()
        ));
        assert!(matches!(
            &s.events[8],
            Event::Click { col: 11, row: 22, mods, delay } if *delay == Duration::from_millis(50) && mods.shift && !mods.ctrl && !mods.alt
        ));
        assert!(matches!(
            &s.events[9],
            Event::MouseDrag { coords, mods, .. } if mods.ctrl && mods.alt && !mods.shift && coords == &vec![(10, 20), (30, 40)]
        ));
        assert!(matches!(
            &s.events[10],
            Event::MouseScroll { col: 12, row: 34, direction: ScrollDirection::Down, mods, .. } if mods.super_key && !mods.ctrl
        ));

        let src_easing = r#"
            Output out.gif
            MouseMove@100ms@EaseInOutElastic 10 10 20 20
            MouseDrag@EaseInOutQuad 30 30 40 40
        "#;
        let s_easing = parse(src_easing).unwrap();
        assert_eq!(s_easing.events.len(), 2);
        assert!(matches!(
            &s_easing.events[0],
            Event::MouseMove { coords, delay, easing: Some(StandardEasing::InOutElastic), .. } if *delay == Duration::from_millis(100) && coords == &vec![(10, 10), (20, 20)]
        ));
        assert!(matches!(
            &s_easing.events[1],
            Event::MouseDrag { coords, delay, easing: Some(StandardEasing::InOutQuadradic), .. } if *delay == Duration::from_millis(50) && coords == &vec![(30, 30), (40, 40)]
        ));
    }

    #[test]
    fn test_window_bar_settings_parsing() {
        let src = r#"
            Output out.gif
            Set WindowBarTitle "My Custom Title Bar"
            Set WindowBarFontFamily "JetBrains Mono"
            Set WindowBarFontSize 14.5
        "#;
        let s = parse(src).unwrap();
        assert_eq!(
            s.settings.window_bar_title.as_deref(),
            Some("My Custom Title Bar")
        );
        assert_eq!(
            s.settings.window_bar_font_family.as_deref(),
            Some("JetBrains Mono")
        );
        assert_eq!(s.settings.window_bar_font_size, Some(14.5));
    }

    #[test]
    fn test_write_tape_script_round_trips_correctly() {
        use crate::script::{
            KeyAction, KeySpec, ModSet, NamedKey, ScrollDirection, write_tape_script,
        };
        use std::path::PathBuf;

        let events = vec![
            Event::Type {
                text: "echo \"hello\"".to_string(),
                delay: Duration::from_millis(100),
            },
            Event::Sleep(Duration::from_millis(500)),
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Char('c'),
                    mods: ModSet {
                        ctrl: true,
                        alt: false,
                        shift: false,
                        super_key: false,
                    },
                },
                action: KeyAction::Press,
                count: 1,
                delay: Duration::from_millis(50),
            },
            Event::Click {
                col: 12,
                row: 34,
                mods: ModSet {
                    ctrl: true,
                    ..ModSet::default()
                },
                delay: Duration::from_millis(50),
            },
            Event::RightClick {
                col: 56,
                row: 78,
                mods: ModSet {
                    shift: true,
                    ..ModSet::default()
                },
                delay: Duration::from_millis(50),
            },
            Event::MouseDrag {
                coords: vec![(1, 2), (3, 4)],
                mods: ModSet::default(),
                delay: Duration::from_millis(50),
                easing: None,
            },
            Event::MouseMove {
                coords: vec![(5, 6), (7, 8)],
                mods: ModSet {
                    alt: true,
                    ..ModSet::default()
                },
                delay: Duration::from_millis(50),
                easing: Some(StandardEasing::InOutElastic),
            },
            Event::MouseScroll {
                col: 9,
                row: 10,
                direction: ScrollDirection::Up,
                mods: ModSet {
                    ctrl: true,
                    shift: true,
                    ..ModSet::default()
                },
                delay: Duration::from_millis(50),
            },
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Control,
                    mods: ModSet {
                        ctrl: true,
                        alt: false,
                        shift: false,
                        super_key: false,
                    },
                },
                action: KeyAction::Press,
                count: 1,
                delay: Duration::from_millis(50),
            },
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Alt,
                    mods: ModSet {
                        ctrl: false,
                        alt: true,
                        shift: false,
                        super_key: false,
                    },
                },
                action: KeyAction::Press,
                count: 1,
                delay: Duration::from_millis(50),
            },
        ];

        let serialized = write_tape_script(
            &events,
            &PathBuf::from("output.gif"),
            Some("bash"),
            80,
            24,
            Some("Catppuccin Mocha"),
        );

        assert!(serialized.contains("Output output.gif"));
        assert!(serialized.contains("Set Shell bash"));
        assert!(serialized.contains("Set Cols 80"));
        assert!(serialized.contains("Set Rows 24"));
        assert!(serialized.contains("Set Theme \"Catppuccin Mocha\""));
        assert!(serialized.contains("Type@100ms \"echo \\\"hello\\\"\""));
        assert!(serialized.contains("Sleep 500ms"));
        assert!(serialized.contains("Ctrl+C"));
        assert!(serialized.contains("Ctrl+Click 12 34"));
        assert!(serialized.contains("Shift+RightClick 56 78"));
        assert!(serialized.contains("MouseDrag 1 2 3 4"));
        assert!(serialized.contains("Alt+MouseMove@EaseInOutElastic 5 6 7 8"));
        assert!(serialized.contains("Ctrl+Shift+MouseScroll 9 10 Up"));
        assert!(serialized.contains("\nCtrl\n"));
        assert!(serialized.contains("\nAlt\n"));

        let parsed = parse(&serialized).unwrap();
        assert_eq!(parsed.outputs, vec!["output.gif"]);
        assert_eq!(parsed.settings.shell, Some("bash".to_string()));
        assert_eq!(parsed.settings.cols, Some(80));
        assert_eq!(parsed.settings.rows, Some(24));
        assert_eq!(
            parsed.settings.theme.name,
            Some("Catppuccin Mocha".to_string())
        );
        assert_eq!(parsed.events.len(), 10);
    }

    #[test]
    fn type_parses_escaped_quotes() {
        let src = r#"
            Output out.gif
            Type "echo \"First line"
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 1);
        match &s.events[0] {
            Event::Type { text, .. } => {
                assert_eq!(text, "echo \"First line");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn strip_comment_handles_escaped_quotes() {
        let src = r#"
            Output out.gif
            Type "echo \"First line # not comment" # real comment
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 1);
        match &s.events[0] {
            Event::Type { text, .. } => {
                assert_eq!(text, "echo \"First line # not comment");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn type_parses_escaped_backslashes() {
        let src = r#"
            Output out.gif
            Type "echo \\"
            Type 'echo \\'
            Type `echo \\`
        "#;
        let s = parse(src).unwrap();
        assert_eq!(s.events.len(), 3);
        match &s.events[0] {
            Event::Type { text, .. } => {
                assert_eq!(text, "echo \\");
            }
            _ => panic!(),
        }
        match &s.events[1] {
            Event::Type { text, .. } => {
                assert_eq!(text, "echo \\");
            }
            _ => panic!(),
        }
        match &s.events[2] {
            Event::Type { text, .. } => {
                assert_eq!(text, "echo \\\\");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn window_shadow_setting_parses() {
        let s = parse(
            r#"
Output out.gif
Set WindowBar Colorful
Set BorderRadius 12
Set WindowShadow true
"#,
        )
        .unwrap();
        assert_eq!(s.settings.window_bar, WindowBarStyle::Colorful);
        assert_eq!(s.settings.border_radius, 12);
        assert!(s.settings.window_shadow);
    }

    #[test]
    fn readme_reference_script_parses_cleanly() {
        // Every non-Source line in README.md's START_REF_SCRIPT block must stay
        // valid `.tape` syntax so the documented reference never drifts.
        let filtered: String = crate::script::REF_SCRIPT
            .lines()
            .filter(|line| !line.trim_start().starts_with("Source "))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = parse(&filtered).expect("README.md reference script must parse cleanly");
        assert!(parsed.settings.window_shadow);
        assert_eq!(parsed.settings.border_radius, 12);
        assert_eq!(parsed.settings.window_bar, WindowBarStyle::Colorful);
    }

    #[test]
    fn parses_resize_focus_and_raw_output() {
        let s = parse(
            r#"
Output out.json
Output out.raw
Resize 120 40
FocusIn
FocusOut
"#,
        )
        .unwrap();
        assert_eq!(s.outputs, vec!["out.json", "out.raw"]);
        assert_eq!(s.events.len(), 3);
        assert!(matches!(
            s.events[0],
            Event::Resize {
                cols: 120,
                rows: 40
            }
        ));
        assert!(matches!(s.events[1], Event::FocusIn));
        assert!(matches!(s.events[2], Event::FocusOut));

        // Round-trip through the tape writer.
        let written =
            crate::script::write_tape_script(&s.events, Path::new("out.json"), None, 80, 24, None);
        let reparsed = parse(&written).unwrap();
        assert_eq!(reparsed.events.len(), 3);
        assert!(matches!(
            reparsed.events[0],
            Event::Resize {
                cols: 120,
                rows: 40
            }
        ));
        assert!(matches!(reparsed.events[1], Event::FocusIn));
        assert!(matches!(reparsed.events[2], Event::FocusOut));
    }

    #[test]
    fn rejects_invalid_resize_and_focus_args() {
        assert!(parse("Resize 80").is_err());
        assert!(parse("Resize 80 24 10").is_err());
        assert!(parse("Resize 0 24").is_err());
        assert!(parse("Resize 80 0").is_err());
        assert!(parse("FocusIn extra").is_err());
        assert!(parse("FocusOut extra").is_err());
    }
}
