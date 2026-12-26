# Showcase of a floating macOS-style window with drop shadow, rounded corners,
# colorful window controls, custom static window bar title/font, preset theme,
# and rich ANSI text styles.

Output floating_window.gif
Output floating_window.svg

Require bash

Set Shell bash --norc --noprofile
Env PS1 "> "

Set Width 960
Set Height 460
Set FontFamily "JetBrains Mono"
Set FontSize 20
Set Theme "Catppuccin Mocha"
Set Margin 48
Set MarginFill "#674EFF"
Set Padding 22
Set BorderRadius 12
Set WindowShadow true
Set WindowBar Colorful
Set WindowBarSize 36
Set WindowBarTitle "evp — Floating macOS Window"
Set WindowBarFontFamily "JetBrains Mono"
Set WindowBarFontSize 15
Set Framerate 30
Set PlaybackSpeed 1.0
Set TypingSpeed 35ms

Sleep 400ms
Type "printf '\\033[1mBold\\033[0m \\033[3mItalic\\033[0m \\033[4mUnderline\\033[0m \\033[9mStrike\\033[0m \\033[2mDim\\033[0m \\033[7mInverse\\033[0m\\n'"
Enter
Sleep 600ms

Type "printf '╭──────────────────────────────╮\\n│  \\033[38;5;214mFloating window + shadow!\\033[0m   │\\n╰──────────────────────────────╯\\n'"
Enter
Sleep 1.2s
