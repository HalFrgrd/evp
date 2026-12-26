# evp Architecture

`evp` is a small Rust CLI that ingests [VHS](https://github.com/charmbracelet/vhs)–format `.tape`
scripts and produces GIF, SVG, or JSON outputs by driving a real shell inside an
embedded [libghostty‑vt](https://github.com/ghostty-org/ghostty) terminal
emulator. The runner captures dense `RawFrame`s and hands them to any
configured raw-frame consumers. CLI rendering does not build a full in-memory
recording; the opt-in `FullRecording` consumer exists for library callers that
need one.

## Build prerequisite for sandboxed environments

`evp` expects a prebuilt libghostty pkg-config bundle under
`assets/libghostty` (`lib/`, `include/`, `share/pkgconfig/`). Generate or
refresh it natively for your host platform (requires Zig 0.17+) with:

`cargo xtask ghostty build`

Or extract the containerized Linux `x86_64-unknown-linux-musl` bundle via Docker:

`docker buildx bake extract-libghostty`

Builds intentionally keep `GHOSTTY_SOURCE_DIR` unset so `libghostty-vt-sys`
uses pkg-config rather than trying to fetch and build Ghostty during Cargo
build scripts.

```
                        try_send
   +----------+   bounded(4096)   +---------------------+
   |  PTY /   | ---RawFrame-----> | RawFrameConsumer(s) |
   |  runner  |                   | gif / svg / json /  |
   |          | <---PTY bytes--+  | FullRecording       |
   +----------+                |  +---------------------+
        |                      |            |
        |                      |            v
        |                      |      <output file> or
        |                      |       Recording
        |                      |
   +-----------------+   +-----------+
   | libghostty-vt   |   |  shell    |
   | Terminal        |   +-----------+
   +-----------------+
```

The PTY thread is the timing master. It is **never** blocked on a downstream
channel — every hand-off uses `try_send`, so the worst case under sustained
consumer back-pressure is a dropped consumer frame, not a stalled terminal.

## Pipeline overview

1. **Parse** the `.tape` source into `Script { settings, env, events, outputs }`
   ([src/script/parser.rs](../src/script/parser.rs)). Durations stay relative.
2. **Spawn raw-frame consumers** as needed: one renderer thread per output
   ([src/renderer.rs](../src/renderer.rs)) and, for library callers that need an
   in-memory recording, one `FullRecording` worker
   ([src/full_recording.rs](../src/full_recording.rs)).
3. **Spawn the shell** in a pseudo-terminal ([src/pty.rs](../src/pty.rs)) and
   construct a `libghostty_vt::Terminal` with the resolved cell grid
   ([src/runner.rs](../src/runner.rs)).
4. **Schedule** every event onto an absolute `Duration` timeline. `Type "abc"`
   is expanded into N single-char events spaced by `TypingSpeed`; `Down 5`
   into 5 key events spaced by `@delay`; `Sleep` advances the cursor without
   emitting an event.
5. **Run loop** (PTY thread): drain the PTY into the terminal, evaluate
   pending waits, fire all events whose deadline has passed, snapshot the
   terminal at every frame deadline, `try_send` clones to raw-frame consumers,
   then `poll(2)` on the PTY fd until the next deadline.
6. **Consume** (consumer threads): each output or library consumer processes
   the runner's dense frames independently and finishes when its receiver
   closes.

## Main runner loop (detailed)

The loop in [src/runner.rs](../src/runner.rs) is deadline-driven rather than
"tick and sleep", which keeps both timing and interactivity stable:

1. **One-time setup**
   - Build PTY + child shell and connect libghostty's write callback to PTY
     writes.
   - Construct a complete absolute event timeline (`build_timeline`), where
     relative script durations are already expanded/scaled.
   - Start any requested raw-frame consumers.

2. **Per-iteration PTY drain**
   - `pty.drain_into(&mut terminal)` feeds all currently available shell bytes
     into libghostty's parser so terminal state stays current before decisions
     are made.

3. **Wait-state resolution**
   - If a `Wait` is active, regex matching runs against either the screen or
     last line (depending on `WaitScope`).
   - On match: unblock timeline progression. On timeout: log warning and
     unblock (matching vhs's pragmatic behaviour).

4. **Event dispatch**
   - While no wait is active and the next scheduled event is due, execute it.
   - `Type`/`Key` writes go to PTY; `Hide`/`Show` toggles a local hidden gate.
   - If hidden, all events except `Show` are skipped.

5. **Frame capture**
   - While frame deadlines are due, capture via ghostty render iterators into
     a dense `RawFrame` (cells + cursor + default colors + `t_ms`).
   - **Non-blocking** `try_send` to each raw-frame consumer. On `Full`,
     increment the consumer dropped-frame counter and continue — the runner
     never stalls on output encoding or recording assembly.

6. **Exit condition**
   - Stop only after the event timeline is exhausted, no wait is active, and
     frame capture has passed `total_duration` (last event + ~4 frame
     intervals so the final state is always captured).

7. **Sleep strategy**
   - Compute the next deadline (next event / frame / wait timeout) and
     `poll(2)` the PTY fd until then so shell output wakes us early.

## Interactive Recording (`evp record`)

The `evp record` subcommand launches an interactive single-paned terminal multiplexer. It lets users run terminal sessions inside a PTY, record their keystrokes/mouse actions directly to a `.tape` file, and simultaneously stream frames to compile a `demo.gif` in real-time.

```
        Termina Events
     (Keyboard, Mouse, Paste)
            │
            ▼
     +─────────────+              PTY writes (raw chars/translated codes)
     │ evp record  │ ────────────────────────────────────────────────────────► +───────────+
     │             │ ◄──────────────────────────────────────────────────────── |   shell   |
     +─────────────+             PTY reads (stdout/stderr bytes)               +───────────+
        │       │
        │       │  Sends dense RawFrames (with mouse coords)
        │       ▼
        │    +─────────────────────+
        │    │ background renderer │ ────► demo.gif
        │    +─────────────────────+
        ▼
     Ratatui Drawing
   (Status Bar + Grid)
        │
        ▼
     host stdout
```

### 1. Dual Polling Loop
`evp record` drives two concurrent input channels inside its central event loop using `crossbeam_channel::select!`:
* **PTY stdout receiver:** Read bytes coming from the running shell, feed them into `libghostty_vt::Terminal`'s parser to maintain the screen grid state, and trigger a Ratatui host screen redraw.
* **Termina event receiver:** Capture keyboard, mouse, paste, and window-resize events from the user's host terminal via `termina::PlatformTerminal`.

### 2. Status Bar and Software Blinking
The host terminal enters an alternate-screen layout rendered via **Ratatui** (`TerminaBackend`). The layout is divided into:
* **Header Line:** Displays `"EVP recording active (X seconds)"` prefixed with a blinking indicator `●` and clickable `[Pause]` / `[Stop]` controls.
* **Divider:** A horizontal border line built using box-drawing characters.
* **Terminal Body:** Renders the actual cells of the `libghostty-vt` terminal grid alongside the terminal's active cursor shape.

### 3. Mouse Coordinate Translation
Because the status bar and divider shrink the vertical height of the terminal viewport by `2` rows:
* When `termina` intercepts mouse click/motion coordinates from the host terminal, `evp record` subtracts `2` from the `row` coordinate before encoding via `libghostty_vt::mouse::Encoder` and forwarding the event to the PTY.
* For live rendering, the translated mouse coordinate is attached to the captured `RawFrame::mouse_cursor` structure so the background GIF/SVG renderer draws the pointer at the correct cell.
* If no mouse movement or click events occur for `> 3s`, the mouse cursor is automatically set to `None` to hide it from all outputs.

### 4. Mouse Movement Simplification (`MouseSegmentTracker`)
To avoid writing thousands of individual high-frequency coordinates to the final `.tape` script, mouse movements are simplified geometrically:
* **Collinearity validation:** Consecutive movements (`MouseMove`/`MouseDrag` actions) are buffered in a segment. For each new point, a distance formula checks if it lies within a `1.5` cell tolerance of the straight line segment between the start and end coordinates.
* **Segment breaking:** A segment is flushed as a single timed tape event (`MouseMove@<dur>` / `MouseDrag@<dur>`) when collinearity is broken, when a pause of `> 1s` is detected, or when mouse button states change.

### 5. Host Terminal Integration & Advanced Protocols
To act as a standard multiplexer during interactive `evp record` sessions, `evp` manages the host terminal state and implements high-level terminal protocol integrations:
* **RAII Capability Management (`TerminalCapabilityGuard`):** At startup, `evp` snapshots the original `/dev/tty` `termios` configuration before enabling raw mode, alternate screen, Kitty keyboard progressive enhancement (`DISAMBIGUATE_ESCAPE_CODES | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS`), SGR mouse tracking, and bracketed paste. On exit or panic, `Drop` pops protocol modes and restores the exact saved `termios` state.
* **Keyboard Forwarding:** Keystrokes (press, repeat, and release) are routed through `libghostty_vt`'s key encoder (`KeyTranslator`), which honors the inner PTY application's active terminal modes. Only press/repeat events are recorded into the `.tape` file.
* **Bracketed Paste Mode:** Pasted text from the host terminal is intercepted as a `termina::Event::Paste`, recorded as a `Type` statement in the `.tape` file, and forwarded to the PTY (wrapped in `\x1b[200~...\x1b[201~` when the guest has bracketed paste enabled).
* **Locked Recording Geometry:** Host window resize events update the Ratatui host viewport, while keeping the recorded guest PTY `(cols, rows)` fixed so active background GIF/SVG renders retain consistent frame dimensions.

## Streaming pipeline

| Thread        | Owns                                                         | Responsibility                                                                |
|---------------|--------------------------------------------------------------|-------------------------------------------------------------------------------|
| **PTY/runner**| `Terminal`, `Pty`, `KeyTranslator`, capture iterators        | Drive the VT, pump the script timeline, capture raw frames.                  |
| **renderer**  | gif/svg/json encoder state, output file                      | Write one output incrementally as frames arrive.                             |
| **FullRecording** | `RecordingBuilder`                                      | Optional library-only in-memory `Recording` assembly.                        |

### Channels

Raw-frame consumer channels are bounded `crossbeam_channel`s with capacity `4096`
([src/render_common.rs](../src/render_common.rs)):

- `runner -> consumer`: PTY thread `try_send`s clones directly to each
  consumer; full or disconnected = drop that consumer forward.

The PTY loop never waits for a slow consumer. In practice the workers keep up
easily on release builds.

### Sender-drop discipline (deadlock avoidance)

Each consumer worker exits its `rx.recv()` loop only when **all** senders drop.
`RendererHandle` exposes a `tx: Sender<RawFrame>` clone for the runner; it must
be dropped *before* `JoinHandle::join` is called, otherwise the worker can never
finish:

```rust
// src/renderer.rs
let RendererHandle { tx, join } = self;
drop(tx);                        // drop the clone exposed to the runner
match join { RendererJoin::Gif(h) => h.join(), … }
```

### libghostty thread safety

libghostty objects (`Terminal`, render iterators) are `!Send + !Sync` and
never cross thread boundaries. Only owned `RawFrame` values (plain
`Vec<CellSnap>` + cursor state) move between threads.

## Public API surfaces

The library exposes stats-only, recording, and streaming render paths:

- `evp::run(&Script) -> RunStats` — drives the script without attaching any
   consumers.
- `evp::run_and_return_recording(&Script) -> RunOutput` — attaches the
   `FullRecording` consumer and returns an in-memory `Recording`.
- `evp::run_and_render(&Script, Vec<(RendererBackend, PathBuf)>)` — spawns one
   renderer thread per output, streams frames to all of them, and returns
   `RunStats`.
- `evp::run_and_render_gif(&Script, RenderOptions, PathBuf)` — convenience
   wrapper for one GIF output.
- `evp::run_and_render_svg(&Script, SvgOptions, PathBuf)` — convenience
   wrapper for one SVG output.
- `evp::run_and_render_json(&Script, PathBuf)` — convenience wrapper for one
   JSON `Recording` output.
- `evp::render_gif(&Recording, &RenderOptions, &Path)` /
  `evp::render_svg(&Recording, &SvgOptions, &Path)` /
  `evp::render_json(&Recording, &Path)` — render an existing in-memory
  `Recording`.

The CLI (`src/bin/evp.rs`) dispatches on every output extension and calls the
multi-renderer streaming entry point.

## Rendering internals

All streaming renderers consume `RawFrame`s directly from the runner. GIF and
SVG never touch a full `Recording` during a streaming run; JSON builds the same
intermediate `Recording` format in its own consumer thread because JSON output
is that recording.

### GIF path ([src/render_gif.rs](../src/render_gif.rs))

1. **Font + geometry**
   - Resolve `Set FontFamily` / `Set Font` (embedded family alias, file path,
     or system font) via `src/font.rs`, falling back to the embedded
     JetBrainsMono Nerd Font Mono family + Noto/Unifont fallbacks.
   - Compute CSS-compatible cell metrics (`M` advance + scaled line height).

2. **Streaming 256-color delta worker**
   - Construct a global 256-color palette interpolated in CIE Lab space from
     the active terminal theme (`0..16` ANSI base16, `16..232` 6×6×6 Lab cube,
     `232..254` grayscale ramp, `254` exact `MarginFill`, and `255`
     `TRANSPARENT_COLOR_INDEX`).
   - In the worker thread, loop on `rx.recv()`:
     - skip frames that are visually identical to the previous frame and fold
       their elapsed duration into the pending frame's GIF centisecond delay,
     - rasterize only dirty cells into an indexed buffer (`TRANSPARENT_COLOR_INDEX`
       everywhere unchanged) while maintaining a full `composited_buf` of the
       previous screen for accurate edge anti-aliasing,
     - stream each frame directly into `gif::Encoder` with
       `DisposalMethod::Keep`.

3. **Rasterization details**
   - Cache color-independent `ab_glyph` glyph coverage bitmaps (`GlyphCache`)
     keyed by `(font_idx, glyph_id, scale_x, scale_y)`.
   - Propagate dirtiness across wide-character (`2`-column) cell pairs and
     render dirty cells in two passes — **Pass 1** paints cell backgrounds and
     **Pass 2** composites foreground glyphs, underlines, and strikethroughs —
     preventing adjacent backgrounds from clipping wide glyphs.
   - Draw braille cells analytically as anti-aliased dots, stretch box-drawing
     glyphs to cell boundaries, render window bar decorations (`Colorful` or
     `Rings`) and mouse pointer/click/drag overlays, and mask rounded corners.

### SVG path ([src/render_svg.rs](../src/render_svg.rs))

1. **Frame collection & span extraction**
   - The SVG worker receives `RawFrame`s over its bounded channel and buffers
     them until the session ends (avoiding a separate `Recording` key/diff pass,
     while giving the optimizer global visibility across the timeline).
   - Consecutive frames are collapsed into time-bounded spans (`CellSpan`,
     `CursorSpan`, `MouseSpan`, and `TitleSegment`), and row transitions are
     split so typing animations on a row align cleanly without overlapping
     lifetimes.

2. **Multi-pass DOM & SMIL optimization**
   - Adjacent text cells with matching styles and timeframes are merged into
     row-level `<text>` / `<tspan>` elements (`group_text_elements_by_row_and_time`,
     `optimize_tspans`, `optimize_rows`, `group_text_elements_final`), with
     trailing newlines appended so selecting and copying text from a playing
     SVG in a browser preserves line breaks.
   - Background rectangles are coalesced spatially and across vertical scroll
     animations (`optimize_bg_rects`, `optimize_bg_rect_scroll`).
   - Box-drawing, block-element, and braille characters are emitted as crisp
     `<svg>` / `<path>` / `<rect>` / `<circle>` vector primitives paired with
     invisible selectable text.
   - Frequent colors are hoisted into compact CSS classes (`.c0`, `.c1`, …),
     and `.svgz` outputs stream through `flate2::write::GzEncoder`.

3. **Font subsetting & animation model (SMIL)**
   - Used characters per font face are subsetted into base64 WOFF2 `@font-face`
     rules via `font-subset` (falling back to full-font embedding if font
     permissions disallow subsetting, or omitting non-embeddable fonts).
   - A root `<animate id="t" ... begin="0s;t.end"/>` element drives loop timing
     without JavaScript; dynamic elements toggle visibility via `<set>` or
     discrete `<animate>` keyTimes, while single-frame `Screenshot` SVGs omit
     all SMIL elements.

4. **Tradeoffs vs GIF**
    - Pros: selectable/searchable vector text, crisp scaling at any DPI,
      self-contained subsetted WOFF2 fonts, and typically much smaller files.
    - Cons: requires a viewer with SMIL animation support (all modern browsers;
      note that GitHub `<img>` embeds disable text selection inside SVGs).

### JSON path ([src/render_json.rs](../src/render_json.rs))

The JSON backend is a first-class renderer selected by `.json` outputs (e.g. via `--output demo.json`). It consumes dense `RawFrame`s on its own thread, folds them
with the shared `RecordingBuilder`, then writes the pretty-printed
intermediate `Recording` JSON when the runner closes the channel.

## Recording format

`Recording` is plain Rust data with `serde` derives, so it round-trips
cleanly to JSON:

```rust
struct Recording {
    cols: u16, rows: u16, framerate: u32,
    cell_width_px: u32, cell_height_px: u32, padding_px: u32,
    frames: Vec<Frame>,
}
enum Frame {
    Key  { t_ms, cursor, default_fg, default_bg, cells: Vec<CellSnap> },
    Diff { t_ms, cursor, default_fg, default_bg, changes: Vec<CellChange> },
}
```

A `CellSnap` is a UTF-8 grapheme cluster + fg/bg + 1 byte of style flags
(bold, italic, underline, inverse, strikethrough). Keyframes are inserted
every `framerate * 5` frames so random-access reconstruction (used by the
non-streaming renderer paths and `Recording::reconstruct(i)`) is bounded.

Empty diff frames (no `changes`) are intentional — they keep the timeline
aligned with the framerate so cursor blink and default-color changes still
animate.

## Key translation

VHS keys are turned into PTY bytes by [src/keys.rs](../src/keys.rs), which
wraps libghostty's own `key::Encoder`. The encoder is refreshed from the
terminal's mode state before every press (`set_options_from_terminal`) so
DECCKM, modifyOtherKeys, kitty progressive enhancement etc. are honoured
exactly the same way they would be for an interactive user. Plain `Type`
text bypasses the encoder and is written as raw UTF-8.
