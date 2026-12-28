# evp

<div align="center">

[![CI](https://github.com/HalFrgrd/evp/actions/workflows/ci.yml/badge.svg)](https://github.com/HalFrgrd/evp/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/HalFrgrd/evp)](https://github.com/HalFrgrd/evp/blob/master/LICENSE)
[![Latest Release](https://img.shields.io/github/v/release/HalFrgrd/evp)](https://github.com/HalFrgrd/evp/releases)

**evp is a CLI tool to make beautiful terminal recordings.**

</div>

> [!WARNING]
> evp is still a work in progress and there will be breaking changes without warning.

You create a `.tape` file and run `evp demo.tape` to produce smooth, high quality, portable GIF or SVG demos.
evp is a rewrite of [VHS](https://github.com/charmbracelet/vhs) with some key improvements.

See it in action below:

![Demo](https://github.com/HalFrgrd/evp/releases/download/assets/evp_demo.gif)


## VHS comparison
evp extends [VHS](https://github.com/charmbracelet/vhs) in these ways:
- Significantly faster. No more skipped frames when creating demos in GitHub Actions!
    - Frames are written to the GIF file as the recording session runs.
    - When the recording finishes, the GIF file is instantly ready.
- Animated SVGs:
    - Super crisp demos
    - You can select and copy text from the SVG as it is playing!
    - Fonts are embedded into the SVG so the demos are portable (fonts are subsetted before embedding)
    - SVG screenshots
    - [Box-drawing chars](https://en.wikipedia.org/wiki/Box-drawing_characters) are rendered as SVG shapes. Don't worry, an invisible character is written to the SVG so selecting and copying text works as expected.
- Supports [Kitty extended keycodes](https://sw.kovidgoyal.net/kitty/keyboard-protocol/). e.g:
    - `Ctrl+Shift+Alt+Left`
    - `Command+Alt+PageUp`
- Supports the [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/) (RGB, RGBA, and PNG payloads, z-index layering above/below text, and live frame updates — rendered to GIF, 24-bit PNG screenshots, and lossless SVG).
- Specify full shell path with arguments. e.g.:
    - `Set Shell bash --init-file test.rc`
    - `Set Shell yazi` you can specify any program, not just a shell!
- evp has no runtime dependencies
    - Prebuilt binaries are published for Linux (statically linked [musl](https://www.musl-libc.org/)), macOS (Apple Silicon & Intel), and FreeBSD
    - A collection of useful fonts are embedded into evp
- Mouse support: you can script mouse clicks, dragging, movement <img src="https://github.com/HalFrgrd/evp/releases/download/assets/mouse_small.gif" alt="mouse_small" width="500" />
- Set the terminal size by number of rows / cols or by number of pixels.
- Mid-session terminal resize support (`Resize <cols> <rows>`, sending `SIGWINCH` and mode 2048 reports).
- Coming soon: snapshot process metrics to help debug interactive use
- Coming soon: key event name overlay
## Install and Usage

### Quick install: `install.sh`

> [!TIP]
> No `sudo` required!
```bash
curl -sSfL https://github.com/HalFrgrd/evp/releases/latest/download/install.sh | sh
```

### Cargo (`cargo-binstall`)

Install a prebuilt release binary without compiling:
```bash
cargo binstall evp
```

### Nix

With Nix flakes enabled:
```bash
# Run directly without installing
nix run github:HalFrgrd/evp -- --version

# Or build from a local checkout
nix build

# Verify flake evaluation and format Nix files
nix flake check --no-build
nix fmt

# Enter a development shell with Rust 1.100+ and libghostty-vt pre-staged
nix develop
```

After installing, you can:
- **Start from a reference script, edit it, then run `evp demo.tape`**:
  ```bash
  # Generate a reference script:
  evp print-ref-script > demo.tape

  # Edit the tape file with your editor (e.g. vim demo.tape), then get evp to create a gif from it:
  evp demo.tape
  ```
  If you already have a VHS script, you can run:
  ```bash
  evp --mimic-vhs demo.tape
  ```

- **Or you can run `evp record`**:
  You can record your live terminal sessions directly to a `.tape` file and a corresponding `.gif`! evp turns your terminal into raw mode and captures all keystrokes, mouse clicks, drags, movements, and scrolling:
  ```bash
  # Record your session (saves to demo.tape and demo.gif by default)
  evp record

  # Customize the outputs, shell, theme, and geometry:
  evp record --output my_demo.tape --output demo.svg --shell zsh --theme "Catppuccin Mocha" --cols 100 --rows 40
  ```
  When you are done, simply exit the subshell (e.g., type `exit` or press `Ctrl+D`). evp will write the formatted `demo.tape` script and `demo.gif` of your session!
  Then tweak `demo.tape` to your liking, and run `evp demo.tape` to produce a new GIF:

  ![evp Record Demo](https://github.com/HalFrgrd/evp/releases/download/assets/evp_record_demo.gif)



### Using evp in CI
For automated rendering in workflows, pipelines, or containers, see [evp in CI](docs/ci.md).

### Architecture
For internals on the PTY runner, streaming renderers, and `evp record`, see [Architecture](docs/architecture.md).



## Technology
evp runs a shell inside an embedded [libghostty](https://ghostty.org) terminal.
This allows us to support advanced terminal features in a headless environment such as: complex key combinations; key press and key release events; pixel-accurate mouse input (`DECSET 1016` / SGR-Pixels); legacy escape codes; and the [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).

The SVG animations use [SMIL](https://developer.mozilla.org/en-US/docs/Web/SVG/Guides/SVG_animation_with_SMIL).
Fonts are embedded into the SVG using [this method](https://stackoverflow.com/questions/79680618/how-to-embed-a-font-inside-a-svg-file).
A custom optimizer reduces the file size and complexity.
All the text on one terminal row is rendered inside of a `<text>` span which helps the browser copy the right text when you select and copy from the SVG.

GIF rendering: a 256 color palette is setup at the start and reused for nearly all frames.
Only minimal diffs between frames are written to the file.
This yields exceptionally small GIF file sizes.


## Script Reference

evp supports a superset of VHS `.tape` script language. Below is a complete template of all supported commands, settings, and events in the evp `.tape` script language:

<!-- START_REF_SCRIPT -->
```tape
# --- Output & Dependencies ---
Output demo.gif                     # Target output file (supports .gif, .svg, .svgz, .json, .stats, .raw)
Output demo.json                    # Multiple outputs are supported. You can use the `--output demo.svg` flag also.
Output demo.svg                     # Recommended
Output demo.svgz                    # gzip-compressed svg, less widely supported
Output demo.stats                   # Reports performance stats, wait timeouts, and child exit status
Output demo.raw                     # Tees raw PTY output bytes (escape sequences included) for protocol tests
Require curl                        # Assert that curl is available on system PATH
Source common.tape                  # Inline another tape file

# --- Shell & Typography Settings ---
Set Shell bash                      # Configure shell execution path (e.g. bash, zsh, fish)
Set Shell bash --norc               # evp supports any command as the "shell"
Set Shell yazi                      # You can boot right into your TUI

Set Theme "Catppuccin Mocha"        # Predefined theme preset (`evp themes`) or inline JSON theme object
Set FontFamily "JetBrains Mono"     # Font family name or path to .ttf/.otf/.woff2 (alias: `Set Font`)
Set FontSize 20                     # Font size in pixels
Set LineHeight 1.2                  # Line spacing multiplier
Set LetterSpacing 0                 # Extra pixels added to each character cell width

# --- Window, Layout & Chrome Settings ---
Set Width 800                       # Terminal window width in pixels
Set Height 400                      # Terminal window height in pixels
Set Cols 100                        # Set terminal width in columns (`Set Width` takes precedence; alias: `Set Columns`)
Set Rows 30                         # Set terminal height in rows (`Set Height` takes precedence)
Set Padding 20                      # Inner padding between terminal grid and window frame
Set Margin 40                       # Outer margin around window frame
Set MarginFill "#6B50FF"            # Background colour of outer margin area
Set BorderRadius 12                 # Corner radius of the terminal window frame in pixels
Set WindowShadow true               # Floating macOS-style drop shadow + subtle 1px window edge highlight
Set WindowBar Colorful              # Window controls style: None, Colorful, ColorfulRight, Rings, RingsRight
Set WindowBarSize 36                # Height of the window bar in pixels
Set WindowBarTitle "My Terminal"    # Static window bar title (overrides dynamic OSC title updates)
Set WindowBarFontFamily "JetBrains Mono" # Font family or file path for the window bar title
Set WindowBarFontSize 15            # Font size in pixels for the window bar title

# --- Timing, Cursor & Wait Defaults ---
Set Framerate 30                    # Recording framerate in FPS (aliases: `Set FrameRate`, `Set FPS`)
Set PlaybackSpeed 1.0               # Timeline speed multiplier (>1.0 speeds up, <1.0 slows down)
Set TypingSpeed 50ms                # Default speed/interval between typed characters
Set CursorBlink true                # Enable or disable cursor blinking (true/false)
Set WaitTimeout 15s                 # Default timeout for `Wait` directives
Set WaitPattern ">$"                # Default regex used by `Wait` when no `/regex/` is given

# --- Child Process Environment ---
Env PS1 "$ "                        # Set environment variables for the shell process

# --- Playback & Timeline Controls ---
Sleep 1s                            # Pause playback for a duration (e.g. 500ms, 1.5s, 2m)
Hide                                # Hide subsequent commands from recording output
Show                                # Resume recording commands to output files
Resize 120 40                       # Resize terminal grid to <cols> <rows> mid-session (sends SIGWINCH + mode 2048 report)
FocusIn                             # Send focus-gained report (CSI I) if focus reporting (mode 1004) is enabled
FocusOut                            # Send focus-lost report (CSI O) if focus reporting (mode 1004) is enabled
Screenshot frame.png                # Capture the current terminal window frame as PNG, SVG, SVGZ, JSON, TXT, or ASCII
Screenshot frame.svg
Screenshot frame.svgz
Screenshot frame.json
Screenshot frame.txt
Screenshot frame.ascii

# --- Clipboard Controls ---
Copy "text to clipboard"            # Copy a string into the virtual clipboard
Paste                               # Paste current clipboard contents into terminal (respects bracketed paste)

# --- Keyboard & Input Events ---
Type "echo 'hello'"                 # Type text at the current default TypingSpeed
Type@10ms "fast typing"             # Type text at an overridden speed of 10ms
Enter                               # Named keys: Enter, Tab, Space, Backspace, Delete, Insert, Escape, Up/Down/Left/Right, Home, End, PageUp, PageDown, F1-F12
Backspace 5                         # Repeat a key N times (press Backspace 5 times)
Down@50ms 5                         # Repeat a key N times with a per-press delay
Ctrl+C                              # Press key combination (modifiers: Ctrl, Alt/Option, Shift, Super/Cmd/Command)
Ctrl+Shift+Alt+Left                 # Extended Kitty keyboard combinations are supported
F5                                  # Function keys F1 through F12
Press Down                          # Explicitly hold a key down
Release Down                        # Explicitly release a held key

# --- Mouse Controls ---
Click 10 20                         # Left click at column 10, row 20
RightClick 10 20                    # Right click at column 10, row 20
Shift+Click 10 20                   # Shift + Left click at column 10, row 20
Ctrl+RightClick 10 20               # Ctrl + Right click at column 10, row 20
DoubleClick 10 20                   # Double click at column 10, row 20
MouseMove@1.2s 0 0 10 15 30 10 40 40     # Move cursor along a smooth Catmull-Rom spline curve passing through (0,0), (10,15), (30,10), and (40,40)
MouseMove@1.2s@EaseInOutElastic 0 0 10 15 40 40 # Move cursor along a spline curve with EaseInOutElastic easing curve override
Shift+Ctrl+MouseDrag@EaseInOutQuad 0 0 10 15 40 40 # Left click and drag along a spline curve holding Shift+Ctrl
Ctrl+MouseScroll 10 20 Up           # Scroll mouse wheel Up or Down at column 10, row 20 holding Ctrl

# --- Wait / Synchronization ---
Wait                                # Wait using the default `Set WaitPattern` regex
Wait /regex/                        # Wait for output matching regular expression
Wait+Screen /regex/                 # Wait scanning full screen instead of only the last line
Wait+Line /regex/                   # Explicitly wait scanning last line only (default)
Wait@1s /regex/                     # Wait with an overridden timeout of 1s (default is 15s)
Wait+Line@1s /regex/                # Wait scanning last line with 1s timeout override
Wait+Screen@1s /regex/              # Wait scanning full screen with 1s timeout override
```
<!-- END_REF_SCRIPT -->

## Examples

See [docs/examples.md](docs/examples.md) for a showcase of pre-rendered GIF animations demonstrating custom themes, layout controls, mouse input scripting, and window title bars.

## Serving SVGs / SVGZs

Unfortunately, GitHub doesn't support embeddable SVGs in such a way that you can select text from the SVG.


## Acknowledgments

### VHS

evp is based on the [VHS](https://github.com/charmbracelet/vhs) project.
They share little code but evp does try to use the same `.tape` file format.

The colour themes in [`assets/vhs-themes.json`](assets/vhs-themes.json) are taken from the [VHS](https://github.com/charmbracelet/vhs) project and are licensed under the MIT License. See [licenses/VHS-MIT.txt](licenses/VHS-MIT.txt) for the full license.

### Font providers

Some fonts are embedded inside the evp binary. See licenses in [license](licenses/) for the full license text.
