# AGENTS

Notes for coding agents (and humans) working in `evp`. Keep this short — it should help you avoid stepping on the same rakes we already found.

## Build & Run Invariants

- **Host-Native Default Target**: `cargo build`, `cargo test`, `cargo clippy`, and `cargo xtask` compile for the native host target (macOS or Linux) by default (`./target/release/evp`). Static Linux musl builds pass `--target x86_64-unknown-linux-musl` explicitly in CI and Dockerfiles.
- **Workspace Layout**: The Cargo workspace contains `evp` (root), `evp_helper_tool` (TUI test fixture), and `xtask` (unified build, CI, comparison, and GIF analysis tooling).
- **Prebuilt Ghostty**: Builds always link against the prebuilt `libghostty-vt` pkg-config bundle in `assets/libghostty`; do not rely on vendored Ghostty fetches from `libghostty-vt-sys`. Keep `GHOSTTY_SOURCE_DIR` unset.
- **Build / Refresh Ghostty Artifact**:
  - Native host (macOS, Linux, FreeBSD with Zig 0.17+): `cargo xtask ghostty build`
  - Containerized Linux musl: `docker buildx bake extract-libghostty`
- **Performance Profile**: A release build is required for timing or smoke testing — debug is 15–20× slower because of glyph rasterization and palette matching:
  - Debug: ~200ms/frame
  - Release: ~14ms/frame
- **Smoke test**: `./target/release/evp ./examples/hello.tape --output /tmp/x.gif`
- **Trace logs**: Append `--log-level trace` (very chatty).
- **Code Formatting**: Always run `cargo fmt` after making edits to Rust files, and ensure `cargo clippy --workspace --all-targets -- -D warnings` passes cleanly.

## Unified Font Architecture (`src/font.rs`)

- **Centralized Source of Truth**: All font loading, glyph fallback selection, and cell metrics calculations are centralized in `src/font.rs`. Avoid ad-hoc font parsing or loading.
- **Lazy Decompression**: Embedded WOFF2 files (JetBrains Mono Nerd Font Mono variants, Noto Sans Mono, Noto Emoji, Noto Sans Symbols 2, CJK JP subset, Unifont Upper/CSUR) are compiled directly from `assets/fonts/*.woff2` and lazily decompressed to TTF once at runtime using `OnceLock`.
- **FontSet**: Holds loaded fonts and ordered style-specific indices. `FontSet::select_for_char` walks the list to find the first face covering the character, falling back to the primary regular font if none do. Custom fonts (loaded by file path or system font family name) retain the embedded fallback chain for symbols, emoji, and CJK glyphs.
- **Script Settings**: Font selection is configured strictly via `.tape` settings (`Set FontFamily ...` or `Set Font ...`). The `--font` CLI option has been removed.

## SVG Renderer & Font Embedding (`src/render_svg.rs`)

- **Multi-Pass Span Optimizer**: The SVG worker collects `RawFrame`s until the session ends, extracts per-cell, cursor, mouse, and window-title time spans, and runs row/tspan/background-rect/scroll optimization passes to emit compact SMIL (`<set>` / `<animate>`) SVG or gzipped `.svgz` files.
- **Subsetting with Graceful Fallback**: Uses `font-subset` to create base64-encoded WOFF2 `@font-face` subsets containing only the glyphs used in the recording. If a font's permissions disallow subsetting (or subsetting fails), it falls back to embedding the full font; bitmap-only or non-embeddable fonts are omitted with a CSS comment.
- **Conditional Embedding**: Only font faces actually selected by rendered characters are embedded (box-drawing and braille characters are rendered directly as vector shapes).

## Streaming Render Pipeline (Must-Know)

`evp` runs the runner plus one raw-frame consumer worker per output or library recording request:
1. **PTY/runner** — drives libghostty + the script timeline. Captures one `RawFrame` per frame deadline and hands clones to consumers with non-blocking sends.
2. **RawFrameConsumer worker** — gif/svg/json renderers write output files; the optional `FullRecording` consumer builds an in-memory `Recording`.

### Hard Rules

- **PTY Thread Must Never Block**: The PTY thread uses `try_send` on each consumer channel. If a queue is full, the frame is dropped and `raw_frame_consumer_dropped_frames` is logged at the end.
- **Channel Capacity**: Bounded channel capacity is `4096` to absorb startup bursts.
- **Sender-Drop Discipline (The Deadlock Gotcha)**: Every channel has multiple senders (`tx.clone()`). A worker exits its `rx.recv()` loop **only when all senders drop**. If you hold onto a clone past the `join()` call, the worker blocks forever and `JoinHandle::join` deadlocks.
  
  Concretely:
  ```rust
  let RendererHandle { tx, join } = self;
  drop(tx);                  // Drop the clone we exposed to the runner
  match join { ... h.join() } // Now the worker can exit safely
  ```

- **GIF Streaming (`src/render_gif.rs`)**: Single worker thread using `gif::Encoder` with a 256-color CIE Lab theme palette (index `255` reserved for transparency, `DisposalMethod::Keep`). Maintain `composited_buf` across frames so anti-aliased edge blending on delta frames always composites against the true previous screen pixel.

## Threading Invariants

- libghostty types (`Terminal`, render iterators) are `!Send + !Sync`. They stay on the runner thread. Only owned `RawFrame` values (plain `Vec` + cursor + colors) cross thread boundaries.
- The runner does not own a `RecordingBuilder`. Only the optional `FullRecording` consumer builds an in-memory `Recording`.

## Benchmark Conventions

`examples/benchmark_render.rs` is the canonical timing harness. Do not silently change these settings:
- **`Set TypingSpeed 80ms`** — chosen so per-character `Type` events land on distinct frame deadlines at 30 fps (one keystroke ≈ 2-3 frames).
- **`Set Framerate 30`** — matches typical demo output.
- **`RENDER_REPEATS = 4`** — renders the same `Recording` 4 times to filter out cold-cache noise (Pass 1 font loads, allocator warmups).
- Benchmarks build their filesystem fixture under `/tmp/evp-bench-fs-*` and leave them for easy manual rerunning.

## Debug Log Breadcrumbs

Filter logs with:
```bash
RUST_LOG=evp::runner=debug,evp::render_gif=info,evp::render_svg=info ./target/release/evp ...
```
Look for milestones in order:
`spawning pty` -> `applied terminal theme theme=...` -> `render thread finished path=...` -> `frames captured`.
If `render thread finished` doesn't print, it is a renderer-thread deadlock.

## Things That Look Like Bugs But Aren't

- **Empty Diff Frames**: `Frame::Diff` with no `changes` is intentional to keep the timeline aligned with the framerate for animations like cursor blinking.
- **Padding**: The recording extends `total_duration` by ~4 frame intervals past the last script event to keep the final state visible and avoid stuck loops.
- **Pass 1 Slowness**: The first pass of `benchmark_render` is slower due to font loading and allocator warmup.

## Tooling (`xtask`) & Docker Build Environment

- All build, CI, example rendering, GIF frame inspection, and VHS comparison utilities live in `xtask` (`cargo xtask --help`). There are no standalone Python/shell helper scripts.
- `ci/libghostty-pkgconfig.Dockerfile` builds the prebuilt `libghostty-vt` static library, headers, and pkg-config files into `assets/libghostty` (`docker buildx bake extract-libghostty`), while `cargo xtask ghostty build` builds `assets/libghostty` natively on macOS, Linux, or FreeBSD.
- `ci/stress_test.Dockerfile` runs `xtask stress report` against `xtask/tapes/stress_test.tape` to benchmark `evp` vs `vhs`.

## Common Mistakes & Gotchas (From Past Agents)

- **PTY Process Deadlock**: Standard shells (like `dash`/`/bin/sh`) can ignore `SIGHUP` inside virtual PTY/container environments. Always use `SIGKILL` instead of `SIGHUP` to reap child processes in `Child::drop` (`src/pty.rs`), otherwise test suites will deadlock/hang indefinitely.
