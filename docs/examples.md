# evp Examples

This page showcases various `.tape` example scripts and their output animations rendered with evp. All these examples are rebuilt on every push to the master branch by the CI pipeline.

---

## 1. Floating macOS Window & Drop Shadow
Demonstrates `Set WindowShadow true`, `Set BorderRadius`, `Set Margin` / `Set MarginFill`, `Set WindowBar Colorful`, static `Set WindowBarTitle` / `Set WindowBarFontFamily` / `Set WindowBarFontSize`, `Set Theme "Catppuccin Mocha"`, and styled ANSI output (`Bold`, `Italic`, `Underline`, `Strikethrough`, `Dim`, `Inverse`).

* **Tape**: [`examples/floating_window.tape`](../examples/floating_window.tape)
* **Demo**:
  ![Floating Window Demo](https://github.com/HalFrgrd/evp/releases/download/assets/floating_window.gif)

---

## 2. Kitty Graphics Protocol
Demonstrates native [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/) rendering inside evp — including `z=-1` (`BelowText`) translucent gradient banners underneath crisp terminal text, `z=0` (`AboveText`) alpha-blended RGBA images, and live in-place frame updates rendered to both GIF and lossless 24-bit SVG.

* **Tape**: [`examples/kitty_graphics.tape`](../examples/kitty_graphics.tape)
* **Demo**:
  ![Kitty Graphics Demo](https://github.com/HalFrgrd/evp/releases/download/assets/kitty_graphics.gif)

---

## 3. Window Title Bar & Custom Title/Fonts
Shows how to configure macOS-like window decoration controls, set a custom static title bar and custom title font family/size directly in the tape script, or update the title dynamically at runtime.

* **Tape**: [`examples/window_title.tape`](../examples/window_title.tape)
* **Demo**:
  ![Dynamic Window Title Bar Demo](https://github.com/HalFrgrd/evp/releases/download/assets/window_title.gif)

### Static Custom Title & Font Configuration
```tape
# Enable window bar styling
Set WindowBar Rings

# Set a custom static window title
Set WindowBarTitle "My Custom Title Bar"

# Set custom window title font family and size
Set WindowBarFontFamily "JetBrains Mono"
Set WindowBarFontSize 15
```

### Dynamic Title Updates via PTY
```tape
# Set a dynamic terminal title via ANSI OSC sequence
Type "printf '\033]2;My Dynamic Terminal Title\007'"
Enter
Sleep 2s
```

---

## 4. Colors & Themes
Demonstrates evp's support for theme presets and standard ANSI 256 colors.

* **Tape**: [`examples/colors.tape`](../examples/colors.tape)
* **Demo**:
  ![Colors Demo](https://github.com/HalFrgrd/evp/releases/download/assets/colors.gif)

---

## 5. Mouse Support
Demonstrates full mouse interaction support including clicking, dragging, movement, and wheel scrolling.

* **Tape**: [`examples/mouse.tape`](../examples/mouse.tape)
* **Demo**:
  ![Mouse Demo](https://github.com/HalFrgrd/evp/releases/download/assets/mouse.gif)

---

## 6. Keyboard Shortcuts
Shows how complex key combinations and modifiers are recorded and replayed.

* **Tape**: [`examples/keys.tape`](../examples/keys.tape)
* **Demo**:
  ![Keys Demo](https://github.com/HalFrgrd/evp/releases/download/assets/keys.gif)

---

## 7. Custom Shells & TUI Tours
Shows how you can boot directly into full screen TUI applications (like `yazi` or `htop`) instead of a traditional shell.

* **Tape**: [`examples/shell-tour.tape`](../examples/shell-tour.tape)
* **Demo**:
  ![Shell Tour Demo](https://github.com/HalFrgrd/evp/releases/download/assets/shell-tour.gif)

---

## 8. Layout Customization (Padding & Margin)
Demonstrates setting inner padding and outer margins with custom fill colors.

* **Tape**: [`examples/padding.tape`](../examples/padding.tape) / [`examples/margin.tape`](../examples/margin.tape)
* **Demo**:
  ![Padding Demo](https://github.com/HalFrgrd/evp/releases/download/assets/padding.gif)

---

## 9. Embedded Font Customization
Shows how embedded monospace and Nerd Fonts are loaded and rendered.

* **Tape**: [`examples/embedded-font-demo.tape`](../examples/embedded-font-demo.tape)
* **Demo**:
  ![Embedded Fonts Demo](https://github.com/HalFrgrd/evp/releases/download/assets/embedded-font-demo.gif)

---

## 10. Dynamic Terminal Resize
Demonstrates mid-session `Resize <cols> <rows>` directives sending `SIGWINCH` and updating the terminal grid live as a responsive TUI switches between wide two-column, medium, and compact layouts.

* **Tape**: [`examples/resize.tape`](../examples/resize.tape)
* **Demo**:
  ![Dynamic Terminal Resize Demo](https://github.com/HalFrgrd/evp/releases/download/assets/resize.gif)
