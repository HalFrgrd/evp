# Showcase of Kitty graphics protocol support in evp:
# - z=-1 (BelowText) translucent gradient banner with crisp terminal text on top
# - z=0 (AboveText) alpha-blended RGBA emblem
# - Live in-place Kitty image frame updates
# Renders cleanly to both GIF and lossless 24-bit SVG.

Output kitty_graphics.gif
Output kitty_graphics.svg

Set Shell evp_helper_tool kitty-demo

Set Width 960
Set Height 500
Set FontFamily "JetBrains Mono"
Set FontSize 18
Set Theme "Catppuccin Mocha"
Set Margin 44
Set MarginFill "#674EFF"
Set Padding 20
Set BorderRadius 12
Set WindowShadow true
Set WindowBar Colorful
Set WindowBarSize 36
Set WindowBarTitle "evp — Kitty Graphics Protocol"
Set WindowBarFontFamily "JetBrains Mono"
Set WindowBarFontSize 15
Set Framerate 30
Set CursorBlink false

Sleep 3s
