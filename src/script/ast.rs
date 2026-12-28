//! AST types for VHS-format `.tape` scripts.
//!
//! A script is parsed into two collections:
//!   - [`Settings`] : configuration applied before the recording starts
//!     (window geometry, font, theme, default typing speed, framerate, …).
//!   - A list of [`Event`]s : the timeline of actions executed by the runner
//!     (typing, key presses, sleeps, waits, screenshots, …).
//!
//! Time on events is left RELATIVE here (per-event duration / typing-speed
//! deltas). The runner converts the timeline to absolute timestamps once
//! settings such as `TypingSpeed` and `PlaybackSpeed` are known.

use std::time::Duration;

use easing_function::easings::StandardEasing;
use serde::{Deserialize, Serialize};

use crate::{FrameStyle, Theme, WindowBarStyle};

/// Top-level parsed script.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Script {
    /// Output destinations (`Output foo.gif`, `Output foo.svg`, etc.).
    pub outputs: Vec<String>,
    /// Aggregated `Set` directives.
    pub settings: Settings,
    /// Environment variables for the spawned shell.
    pub env: Vec<(String, String)>,
    /// Programs that must exist on `$PATH`, enforced before recording starts.
    pub require: Vec<String>,
    /// Ordered list of timeline events.
    pub events: Vec<Event>,
}

/// All `Set` directives. Defaults match vhs where possible.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub shell: Option<String>,
    pub font_family: Option<String>,
    pub font_size: f32,
    pub width: Option<u32>,  // pixels
    pub height: Option<u32>, // pixels
    pub cols: Option<u16>,   // explicit override
    pub rows: Option<u16>,   // explicit override
    pub padding: u32,
    pub margin: u32,
    pub margin_fill: [u8; 3],
    pub window_bar: WindowBarStyle,
    pub window_bar_size: u32,
    pub window_bar_title: Option<String>,
    pub window_bar_font_family: Option<String>,
    pub window_bar_font_size: Option<f32>,
    pub border_radius: u32,
    pub window_shadow: bool,
    pub line_height: f32,
    pub letter_spacing: f32,
    pub framerate: u32,
    pub playback_speed: f32,
    pub typing_speed: Duration,
    pub theme: Theme,
    pub cursor_blink: bool,
    pub wait_timeout: Duration,
    pub wait_pattern: String,
    pub mimic_vhs: bool,
}

impl Settings {
    pub fn resolved_canvas_width(&self) -> Option<u32> {
        match self.width {
            Some(w) => Some(w),
            None if self.cols.is_some() => None,
            None => Some(1200),
        }
    }

    pub fn resolved_canvas_height(&self) -> Option<u32> {
        match self.height {
            Some(h) => Some(h),
            None if self.rows.is_some() => None,
            None => Some(600),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shell: None,
            font_family: None,
            font_size: 22.0,
            width: None,
            height: None,
            cols: None,
            rows: None,
            padding: 60,
            margin: 0,
            margin_fill: FrameStyle::default().margin_fill,
            window_bar: WindowBarStyle::None,
            window_bar_size: FrameStyle::default().window_bar_size_px,
            window_bar_title: None,
            window_bar_font_family: None,
            window_bar_font_size: None,
            border_radius: 0,
            window_shadow: false,
            line_height: 1.0,
            letter_spacing: 1.0,
            framerate: 50,
            playback_speed: 1.0,
            typing_speed: Duration::from_millis(50),
            theme: Theme::vhs_default(),
            cursor_blink: true,
            wait_timeout: Duration::from_secs(15),
            wait_pattern: ">$".to_string(),
            mimic_vhs: false,
        }
    }
}

/// A single timeline event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    /// Type a literal string. `delay` is the per-character delay (vhs
    /// semantics: `Type@100ms "hi"` => 100ms between each `h` and `i`).
    Type { text: String, delay: Duration },
    /// Sleep for `duration` without sending input.
    Sleep(Duration),
    /// Send a single key event (press/release), optionally repeated. `delay`
    /// is the gap between successive events when `count > 1`.
    Key {
        key: KeySpec,
        action: KeyAction,
        count: u32,
        delay: Duration,
    },
    /// Wait for a regex to appear on the last line / full screen, with a
    /// per-event timeout.
    Wait {
        scope: WaitScope,
        timeout: Duration,
        pattern: String,
    },
    /// Capture a still snapshot to `path`.
    Screenshot(String),
    /// Store text in the tape-local clipboard.
    Copy(String),
    /// Paste the current tape-local clipboard contents into the PTY.
    Paste,
    /// Hide subsequent commands from the recording until [`Event::Show`].
    Hide,
    /// Resume recording after a [`Event::Hide`].
    Show,
    /// Click at coordinates.
    Click {
        col: u16,
        row: u16,
        mods: ModSet,
        delay: Duration,
    },
    /// Right click at coordinates.
    RightClick {
        col: u16,
        row: u16,
        mods: ModSet,
        delay: Duration,
    },
    /// Double click at coordinates.
    DoubleClick {
        col: u16,
        row: u16,
        mods: ModSet,
        delay: Duration,
    },
    /// Click and drag mouse.
    MouseDrag {
        coords: Vec<(u16, u16)>,
        mods: ModSet,
        delay: Duration,
        easing: Option<StandardEasing>,
    },
    /// Move mouse without pressing any buttons.
    MouseMove {
        coords: Vec<(u16, u16)>,
        mods: ModSet,
        delay: Duration,
        easing: Option<StandardEasing>,
    },
    /// Scroll mouse wheel.
    MouseScroll {
        col: u16,
        row: u16,
        direction: ScrollDirection,
        mods: ModSet,
        delay: Duration,
    },
    /// Low-level encoded mouse input sequence.
    MouseInput {
        action: MouseAction,
        button: Option<MouseButton>,
        col: u16,
        row: u16,
        pixel_coords: Option<(u16, u16)>,
        mods: ModSet,
    },
    /// Resize the terminal grid and PTY window mid-session (triggers libghostty
    /// reflow, mode 2048 in-band size report if enabled, and `SIGWINCH`).
    Resize { cols: u16, rows: u16 },
    /// Send a focus-gained report (`CSI I`) when DEC mode 1004 is active.
    FocusIn,
    /// Send a focus-lost report (`CSI O`) when DEC mode 1004 is active.
    FocusOut,
}

/// Scope for `Wait`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum WaitScope {
    /// Last visible line.
    Line,
    /// Full visible screen.
    Screen,
}

/// A logical key press (key + modifier set).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeySpec {
    pub key: NamedKey,
    pub mods: ModSet,
}

/// All named keys evp understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(non_camel_case_types)]
pub enum NamedKey {
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Insert,
    Space,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Shift,
    Control,
    Alt,
    Super,
    ScrollUp,
    ScrollDown,
    /// A single literal character (e.g. the `c` in `Ctrl+C`).
    Char(char),
}

/// Modifier set for a key press.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModSet {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl ModSet {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
    };

    pub fn any(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.super_key
    }
}

/// Action for a key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyAction {
    Press,
    Release,
}

/// Direction for scroll wheel event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollDirection {
    Up,
    Down,
}

/// Action for a mouse event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

/// Identity of mouse buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    WheelUp,
    WheelDown,
}

/// Canonical `(StandardEasing, canonical_name, alternate_normalized_name)` table
/// shared between the `.tape` parser and `.tape` writer.
const EASING_TABLE: &[(StandardEasing, &str, &str)] = &[
    (StandardEasing::Linear, "Linear", "linear"),
    (StandardEasing::InSine, "EaseInSine", "easeinsine"),
    (StandardEasing::OutSine, "EaseOutSine", "easeoutsine"),
    (StandardEasing::InOutSine, "EaseInOutSine", "easeinoutsine"),
    (StandardEasing::InQuadradic, "EaseInQuad", "easeinquadradic"),
    (
        StandardEasing::OutQuadradic,
        "EaseOutQuad",
        "easeoutquadradic",
    ),
    (
        StandardEasing::InOutQuadradic,
        "EaseInOutQuad",
        "easeinoutquadradic",
    ),
    (StandardEasing::InCubic, "EaseInCubic", "easeincubic"),
    (StandardEasing::OutCubic, "EaseOutCubic", "easeoutcubic"),
    (
        StandardEasing::InOutCubic,
        "EaseInOutCubic",
        "easeinoutcubic",
    ),
    (StandardEasing::InQuartic, "EaseInQuart", "easeinquartic"),
    (StandardEasing::OutQuartic, "EaseOutQuart", "easeoutquartic"),
    (
        StandardEasing::InOutQuartic,
        "EaseInOutQuart",
        "easeinoutquartic",
    ),
    (StandardEasing::InQuintic, "EaseInQuint", "easeinquintic"),
    (StandardEasing::OutQuintic, "EaseOutQuint", "easeoutquintic"),
    (
        StandardEasing::InOutQuintic,
        "EaseInOutQuint",
        "easeinoutquintic",
    ),
    (
        StandardEasing::InExponential,
        "EaseInExpo",
        "easeinexponential",
    ),
    (
        StandardEasing::OutExponential,
        "EaseOutExpo",
        "easeoutexponential",
    ),
    (
        StandardEasing::InOutExponential,
        "EaseInOutExpo",
        "easeinoutexponential",
    ),
    (StandardEasing::InCircular, "EaseInCirc", "easeincircular"),
    (
        StandardEasing::OutCircular,
        "EaseOutCirc",
        "easeoutcircular",
    ),
    (
        StandardEasing::InOutCircular,
        "EaseInOutCirc",
        "easeinoutcircular",
    ),
    (StandardEasing::InBack, "EaseInBack", "easeinback"),
    (StandardEasing::OutBack, "EaseOutBack", "easeoutback"),
    (StandardEasing::InOutBack, "EaseInOutBack", "easeinoutback"),
    (StandardEasing::InElastic, "EaseInElastic", "easeinelastic"),
    (
        StandardEasing::OutElastic,
        "EaseOutElastic",
        "easeoutelastic",
    ),
    (
        StandardEasing::InOutElastic,
        "EaseInOutElastic",
        "easeinoutelastic",
    ),
    (StandardEasing::InBounce, "EaseInBounce", "easeinbounce"),
    (StandardEasing::OutBounce, "EaseOutBounce", "easeoutbounce"),
    (
        StandardEasing::InOutBounce,
        "EaseInOutBounce",
        "easeinoutbounce",
    ),
];

pub fn easing_to_name(easing: StandardEasing) -> &'static str {
    for &(e, canonical, _) in EASING_TABLE {
        if e == easing {
            return canonical;
        }
    }
    "Linear"
}

pub fn parse_easing_name(name: &str) -> Option<StandardEasing> {
    let norm: String = name
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    for &(e, canonical, alt) in EASING_TABLE {
        if canonical.eq_ignore_ascii_case(&norm) || alt == norm {
            return Some(e);
        }
    }
    None
}
