//! Translate parsed VHS [`KeySpec`]s and mouse events into PTY byte sequences
//! using libghostty's key and mouse encoders.

use anyhow::Result;
use libghostty_vt::{
    Terminal,
    key::{self, Action, Encoder, Key, Mods, OptionAsAlt},
    mouse,
};

use crate::script::{KeyAction, KeySpec, ModSet, MouseAction, MouseButton, NamedKey};

/// Wraps a libghostty [`Encoder`] tied to a specific [`Terminal`]'s modes.
pub struct KeyTranslator<'a> {
    encoder: Encoder<'a>,
    event: key::Event<'a>,
    buf: Vec<u8>,
}

impl<'a> KeyTranslator<'a> {
    pub fn new() -> Result<Self> {
        Ok(Self {
            encoder: Encoder::new()?,
            event: key::Event::new()?,
            buf: Vec::with_capacity(64),
        })
    }

    /// Encode one [`KeySpec`] into PTY bytes. The returned slice is owned by
    /// `self` and is overwritten on the next call.
    pub fn encode(
        &mut self,
        spec: &KeySpec,
        action: KeyAction,
        terminal: &Terminal<'_>,
    ) -> Result<&[u8]> {
        self.encoder
            .set_options_from_terminal(terminal)
            // `set_options_from_terminal` resets `macos_option_as_alt` to `False`;
            // re-enable it so `Alt+<key>` / `Option+<key>` emits ESC-prefixed
            // sequences consistently on macOS as well as Linux/FreeBSD.
            .set_macos_option_as_alt(OptionAsAlt::True);

        let (lib_key, utf8, unshifted) = lookup_key(spec.key, spec.mods.shift);
        let mods = mods_to_lib(spec.mods);

        self.event
            .set_key(lib_key)
            .set_action(match action {
                KeyAction::Press => Action::Press,
                KeyAction::Release => Action::Release,
            })
            .set_mods(mods)
            .set_utf8(Option::<String>::None)
            .set_unshifted_codepoint('\0');

        // Pass `utf8` only for printable characters when Ctrl is not held so
        // libghostty produces C0 control bytes (e.g. Ctrl+C => 0x03) rather
        // than literal text.
        if !spec.mods.ctrl
            && let Some(text) = utf8
        {
            self.event.set_utf8(Some(text));
        }
        if let Some(cp) = unshifted {
            self.event.set_unshifted_codepoint(cp);
        }

        self.buf.clear();
        self.encoder.encode_to_vec(&self.event, &mut self.buf)?;
        Ok(&self.buf)
    }
}

/// Reusable wrapper around libghostty's mouse encoder and event handles,
/// shared by both the batch runner and `evp record`.
pub struct MouseTranslator<'a> {
    encoder: mouse::Encoder<'a>,
    event: mouse::Event<'a>,
    buf: Vec<u8>,
}

/// Parameters for a single mouse event encoding request.
#[derive(Clone, Copy, Debug)]
pub struct MouseEncodeRequest {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub col: u16,
    pub row: u16,
    pub pixel_coords: Option<(u16, u16)>,
    pub mods: ModSet,
    pub cols: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

impl<'a> MouseTranslator<'a> {
    pub fn new() -> Result<Self> {
        let mut encoder = mouse::Encoder::new()?;
        // Deduplicate repeated motion events inside the same cell for
        // cell-based protocols (X10, UTF-8, SGR 1006, URXVT). SGR-Pixels
        // (mode 1016) ignores this setting and reports every pixel step.
        encoder.set_track_last_cell(true);
        Ok(Self {
            encoder,
            event: mouse::Event::new()?,
            buf: Vec::with_capacity(64),
        })
    }

    pub fn encode(&mut self, req: MouseEncodeRequest, terminal: &Terminal<'_>) -> Result<&[u8]> {
        let pos = if let Some((x_px, y_px)) = req.pixel_coords {
            mouse::Position {
                x: f32::from(x_px),
                y: f32::from(y_px),
            }
        } else {
            let x =
                (f32::from(req.col) * req.cell_width_px as f32) + (req.cell_width_px as f32 / 2.0);
            let y = (f32::from(req.row) * req.cell_height_px as f32)
                + (req.cell_height_px as f32 / 2.0);
            mouse::Position { x, y }
        };

        self.encoder.set_options_from_terminal(terminal);
        self.encoder.set_size(mouse::EncoderSize {
            screen_width: u32::from(req.cols) * req.cell_width_px,
            screen_height: u32::from(req.rows) * req.cell_height_px,
            cell_width: req.cell_width_px,
            cell_height: req.cell_height_px,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        })?;

        let any_pressed = match req.action {
            MouseAction::Press => !matches!(
                req.button,
                Some(MouseButton::WheelUp | MouseButton::WheelDown)
            ),
            MouseAction::Release => false,
            MouseAction::Motion => req.button.is_some(),
        };
        self.encoder.set_any_button_pressed(any_pressed);

        self.event
            .set_action(match req.action {
                MouseAction::Press => mouse::Action::Press,
                MouseAction::Release => mouse::Action::Release,
                MouseAction::Motion => mouse::Action::Motion,
            })
            .set_button(req.button.map(|b| match b {
                MouseButton::Left => mouse::Button::Left,
                MouseButton::Right => mouse::Button::Right,
                MouseButton::Middle => mouse::Button::Middle,
                MouseButton::WheelUp => mouse::Button::Four,
                MouseButton::WheelDown => mouse::Button::Five,
            }))
            .set_position(pos)
            .set_mods(mods_to_lib(req.mods));

        self.buf.clear();
        self.encoder.encode_to_vec(&self.event, &mut self.buf)?;
        Ok(&self.buf)
    }
}

pub(crate) fn mods_to_lib(m: ModSet) -> Mods {
    let mut out = Mods::empty();
    if m.ctrl {
        out |= Mods::CTRL;
    }
    if m.alt {
        out |= Mods::ALT;
    }
    if m.shift {
        out |= Mods::SHIFT;
    }
    if m.super_key {
        out |= Mods::SUPER;
    }
    out
}

/// Map a [`NamedKey`] to `(Key, printable_utf8, unshifted_codepoint)`.
fn lookup_key(k: NamedKey, shift_mod: bool) -> (Key, Option<String>, Option<char>) {
    match k {
        NamedKey::Enter => (Key::Enter, None, None),
        NamedKey::Escape => (Key::Escape, None, None),
        NamedKey::Tab => (Key::Tab, None, None),
        NamedKey::Backspace => (Key::Backspace, None, None),
        NamedKey::Delete => (Key::Delete, None, None),
        NamedKey::Insert => (Key::Insert, None, None),
        NamedKey::Space => (Key::Space, Some(" ".to_string()), Some(' ')),
        NamedKey::Up => (Key::ArrowUp, None, None),
        NamedKey::Down => (Key::ArrowDown, None, None),
        NamedKey::Left => (Key::ArrowLeft, None, None),
        NamedKey::Right => (Key::ArrowRight, None, None),
        NamedKey::PageUp => (Key::PageUp, None, None),
        NamedKey::PageDown => (Key::PageDown, None, None),
        NamedKey::Home => (Key::Home, None, None),
        NamedKey::End => (Key::End, None, None),
        NamedKey::F1 => (Key::F1, None, None),
        NamedKey::F2 => (Key::F2, None, None),
        NamedKey::F3 => (Key::F3, None, None),
        NamedKey::F4 => (Key::F4, None, None),
        NamedKey::F5 => (Key::F5, None, None),
        NamedKey::F6 => (Key::F6, None, None),
        NamedKey::F7 => (Key::F7, None, None),
        NamedKey::F8 => (Key::F8, None, None),
        NamedKey::F9 => (Key::F9, None, None),
        NamedKey::F10 => (Key::F10, None, None),
        NamedKey::F11 => (Key::F11, None, None),
        NamedKey::F12 => (Key::F12, None, None),
        NamedKey::Shift => (Key::ShiftLeft, None, None),
        NamedKey::Control => (Key::ControlLeft, None, None),
        NamedKey::Alt => (Key::AltLeft, None, None),
        NamedKey::Super => (Key::MetaLeft, None, None),
        NamedKey::ScrollUp => (Key::PageUp, None, None),
        NamedKey::ScrollDown => (Key::PageDown, None, None),
        NamedKey::Char(c) => {
            let (key, unshifted, shifted) = char_key_info(c);
            let effective = if shift_mod { shifted.unwrap_or(c) } else { c };
            (key, Some(effective.to_string()), Some(unshifted))
        }
    }
}

/// Map a character to `(logical Key, unshifted base char, shifted char)`.
#[allow(clippy::too_many_lines)]
fn char_key_info(c: char) -> (Key, char, Option<char>) {
    if c.is_ascii_alphabetic() {
        let lower = c.to_ascii_lowercase();
        let upper = c.to_ascii_uppercase();
        let key = match lower {
            'a' => Key::A,
            'b' => Key::B,
            'c' => Key::C,
            'd' => Key::D,
            'e' => Key::E,
            'f' => Key::F,
            'g' => Key::G,
            'h' => Key::H,
            'i' => Key::I,
            'j' => Key::J,
            'k' => Key::K,
            'l' => Key::L,
            'm' => Key::M,
            'n' => Key::N,
            'o' => Key::O,
            'p' => Key::P,
            'q' => Key::Q,
            'r' => Key::R,
            's' => Key::S,
            't' => Key::T,
            'u' => Key::U,
            'v' => Key::V,
            'w' => Key::W,
            'x' => Key::X,
            'y' => Key::Y,
            'z' => Key::Z,
            _ => unreachable!(),
        };
        return (key, lower, Some(upper));
    }

    match c {
        '0' | ')' => (Key::Digit0, '0', Some(')')),
        '1' | '!' => (Key::Digit1, '1', Some('!')),
        '2' | '@' => (Key::Digit2, '2', Some('@')),
        '3' | '#' => (Key::Digit3, '3', Some('#')),
        '4' | '$' => (Key::Digit4, '4', Some('$')),
        '5' | '%' => (Key::Digit5, '5', Some('%')),
        '6' | '^' => (Key::Digit6, '6', Some('^')),
        '7' | '&' => (Key::Digit7, '7', Some('&')),
        '8' | '*' => (Key::Digit8, '8', Some('*')),
        '9' | '(' => (Key::Digit9, '9', Some('(')),
        '-' | '_' => (Key::Minus, '-', Some('_')),
        '=' | '+' => (Key::Equal, '=', Some('+')),
        '[' | '{' => (Key::BracketLeft, '[', Some('{')),
        ']' | '}' => (Key::BracketRight, ']', Some('}')),
        '\\' | '|' => (Key::Backslash, '\\', Some('|')),
        ';' | ':' => (Key::Semicolon, ';', Some(':')),
        '\'' | '"' => (Key::Quote, '\'', Some('"')),
        ',' | '<' => (Key::Comma, ',', Some('<')),
        '.' | '>' => (Key::Period, '.', Some('>')),
        '/' | '?' => (Key::Slash, '/', Some('?')),
        '`' | '~' => (Key::Backquote, '`', Some('~')),
        ' ' => (Key::Space, ' ', Some(' ')),
        _ => (Key::Unidentified, c, None),
    }
}

#[cfg(test)]
mod tests {
    use libghostty_vt::Terminal;

    use super::*;

    fn test_terminal(vt_init: &[u8]) -> Terminal<'static> {
        crate::kitty::ensure_png_decoder_installed();
        let mut term = Terminal::new(80, 24).expect("terminal");
        term.resize(80, 24, 10, 20).expect("resize");
        term.vt_write(vt_init);
        term
    }

    #[test]
    fn mouse_translator_emits_subcell_sgr_pixels_when_mode_1016_enabled() {
        let term = test_terminal(b"\x1b[?1003;1016h");
        let mut tr = MouseTranslator::new().expect("mouse translator");

        let req = |action, button, col, row, pixel_coords| MouseEncodeRequest {
            action,
            button,
            col,
            row,
            pixel_coords,
            mods: ModSet::NONE,
            cols: 80,
            rows: 24,
            cell_width_px: 10,
            cell_height_px: 20,
        };

        // Press at (12, 44) inside cell (1, 2).
        let press = tr
            .encode(
                req(
                    MouseAction::Press,
                    Some(MouseButton::Left),
                    1,
                    2,
                    Some((12, 44)),
                ),
                &term,
            )
            .unwrap()
            .to_vec();
        assert_eq!(press, b"\x1b[<0;12;44M");

        // Sub-cell motion within the SAME cell (1, 2) must still emit distinct pixel events.
        let move1 = tr
            .encode(
                req(
                    MouseAction::Motion,
                    Some(MouseButton::Left),
                    1,
                    2,
                    Some((15, 48)),
                ),
                &term,
            )
            .unwrap()
            .to_vec();
        assert_eq!(move1, b"\x1b[<32;15;48M");

        let move2 = tr
            .encode(
                req(
                    MouseAction::Motion,
                    Some(MouseButton::Left),
                    1,
                    2,
                    Some((18, 52)),
                ),
                &term,
            )
            .unwrap()
            .to_vec();
        assert_eq!(move2, b"\x1b[<32;18;52M");

        // Release at (18, 52).
        let release = tr
            .encode(
                req(
                    MouseAction::Release,
                    Some(MouseButton::Left),
                    1,
                    2,
                    Some((18, 52)),
                ),
                &term,
            )
            .unwrap()
            .to_vec();
        assert_eq!(release, b"\x1b[<0;18;52m");
    }

    #[test]
    fn mouse_translator_deduplicates_same_cell_motion_in_sgr_1006_mode() {
        let term = test_terminal(b"\x1b[?1003;1006h");
        let mut tr = MouseTranslator::new().expect("mouse translator");

        let mk_motion = |col, row, px| MouseEncodeRequest {
            action: MouseAction::Motion,
            button: None,
            col,
            row,
            pixel_coords: Some(px),
            mods: ModSet::NONE,
            cols: 80,
            rows: 24,
            cell_width_px: 10,
            cell_height_px: 20,
        };

        // First motion inside cell (1, 2) -> 1-based cell (2, 3).
        let first = tr
            .encode(mk_motion(1, 2, (11, 42)), &term)
            .unwrap()
            .to_vec();
        assert_eq!(first, b"\x1b[<35;2;3M");

        // Second motion still inside cell (1, 2) -> suppressed by track_last_cell.
        let same_cell = tr
            .encode(mk_motion(1, 2, (18, 55)), &term)
            .unwrap()
            .to_vec();
        assert!(
            same_cell.is_empty(),
            "expected same-cell motion to be suppressed in SGR 1006 mode, got {:?}",
            String::from_utf8_lossy(&same_cell)
        );

        // Moving into cell (2, 2) -> 1-based cell (3, 3) emits immediately.
        let next_cell = tr
            .encode(mk_motion(2, 2, (22, 55)), &term)
            .unwrap()
            .to_vec();
        assert_eq!(next_cell, b"\x1b[<35;3;3M");
    }

    #[test]
    fn mouse_translator_switches_between_sgr_pixels_and_sgr_cells() {
        let mut term = test_terminal(b"\x1b[?1003;1006;1016h");
        let mut tr = MouseTranslator::new().expect("mouse translator");

        let req = MouseEncodeRequest {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            col: 2,
            row: 3,
            pixel_coords: Some((25, 70)),
            mods: ModSet::NONE,
            cols: 80,
            rows: 24,
            cell_width_px: 10,
            cell_height_px: 20,
        };

        // Mode 1016 overrides 1006 when set after it.
        assert_eq!(tr.encode(req, &term).unwrap(), b"\x1b[<0;25;70M");

        // Switching back to mode 1006 emits 1-based cell coordinates.
        term.vt_write(b"\x1b[?1006h");
        assert_eq!(tr.encode(req, &term).unwrap(), b"\x1b[<0;3;4M");

        // Disabling 1006 reverts to default X10 encoding (`ESC [ M cb cx cy`).
        term.vt_write(b"\x1b[?1006l");
        assert_eq!(tr.encode(req, &term).unwrap(), b"\x1b[M #$");
    }
}
