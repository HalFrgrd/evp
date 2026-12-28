# Showcase of mid-session terminal resizing in evp (`Resize <cols> <rows>`).
#
# Runs `evp_helper_tool resize`, which listens for SIGWINCH and adapts its
# layout (wide two-column -> medium -> compact -> wide) as the viewport changes.

Output resize.gif
Output resize.svg

Set Shell evp_helper_tool resize

Set Cols 76
Set Rows 20
Set FontFamily "JetBrains Mono"
Set FontSize 18
Set Theme "Catppuccin Mocha"
Set Margin 40
Set MarginFill "#674EFF"
Set Padding 20
Set BorderRadius 12
Set WindowShadow true
Set WindowBar Colorful
Set WindowBarSize 36
Set WindowBarTitle "evp — Dynamic Terminal Resize"
Set WindowBarFontFamily "JetBrains Mono"
Set WindowBarFontSize 15
Set Framerate 30
Set CursorBlink false

# Wait for initial TUI paint before recording so frame 0 has no startup flash
Hide
Wait+Screen /evp Resize Demo/
Show

# Initial wide two-column layout (76x20)
Sleep 900ms

# Narrow horizontally into medium single-column layout
Resize 56 20
Sleep 900ms

# Shrink both width and height into compact layout
Resize 42 13
Sleep 900ms

# Expand smoothly back through medium to wide
Resize 60 16
Sleep 800ms

Resize 76 20
Sleep 1s
