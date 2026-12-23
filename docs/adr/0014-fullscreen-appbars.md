# 0014 Yield shell controls per fullscreen display

Accepted for the Phase 4 dock and Phase 5 Activities.

Use the [Windows AppBar fullscreen notification](https://learn.microsoft.com/en-us/windows/win32/shell/abn-fullscreenapp)
and foreground changes to schedule an immediate check. The existing hot-corner
timer catches in-place changes such as F11 and borderless game mode. Check
the foreground first. For other screens use the first eligible window in
stacking order and limit background scans to changes and twice a second.

Compare screen-space content to physical monitor bounds, allowing a pixel
at the edges. A normal maximized window leaves the bar's work area reserved.
Skip minimized, cloaked, desktop and shell windows.

Send only GroveShell's bar and persistent dock on covered screens to the
bottom of the stack. Restore them to topmost without activation when
uncovered. Keep both AppBars registered so transitions never reflow other
applications. The dock cannot reveal itself during fullscreen. An explicit
Activities request may still raise its own bar. Default hot corners stay
inactive unless the user has configured an override.
