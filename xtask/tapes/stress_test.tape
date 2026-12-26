# Stress-test tape for the evp/VHS rendering pipeline.
#
# Drives `evp_helper_tool stress-test-program`, which redraws *every cell*
# of a 100×30 grid with a random ASCII codepoint + random fg/bg + random
# modifiers on every byte it receives. The recording captures at 50 fps
# and the script types at 50 chars/second (one keystroke per captured frame)
# for 1 s (50 keystrokes total), which is the worst-case render workload.
#
# The same tape is consumed by both `evp` and `vhs`.

Output stress_test.gif

# VHS expects the shell setting to be the bare executable name.
Set Shell bash
Set FontSize 14
# Pixel geometry chosen so `evp::runner::derive_options` rounds to a
# clean 100×30 grid: cell_w = round(14*0.6) = 8 → 100*8 = 800 wide;
# cell_h = round(14*1.0) = 14 → 30*14 = 420 tall.
Set Width 800
Set Height 420
Set Padding 0
Set Framerate 50

# Fast typing for the prelude so it doesn't eat into the stress_test window.
Set TypingSpeed 1ms
Hide
Type "exec evp_helper_tool stress-test-program"
Enter
Sleep 500ms
Show

# Stress-test run. 20 ms per char = 50 keystrokes/sec, matching the 50 fps
# capture rate so every captured frame sees a repaint.
Set TypingSpeed 20ms
Type "abcdefghijklmnopxrstuvwxyzABCDEFGHIJKLMNO012345678"
Sleep 200ms
