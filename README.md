<p align="center">
  <img src="media/logo.png" alt="GroveShell logo" width="160">
</p>

# GroveShell

GroveShell is an experimental desktop shell for Windows 11, written in Rust
against Win32. It replaces the taskbar with a top bar, per-monitor
workspaces, and a GNOME-style Activities overview. It runs alongside
Explorer, and quitting it brings back the taskbar and your windows. Keep the
[recovery instructions](#recovery-and-diagnostics) handy when you try a new
build.

![The Activities overview](media/activities-overview.png)

## Install

Download `GroveShell-Setup-<version>.exe` from the
[latest release](https://github.com/arjolpanci/GroveShell/releases/latest)
and run it. It installs GroveShell into Program Files, adds it to the Start
menu, and can start it when you sign in. You need Windows 11 x64 and
administrator rights. The installer isn't code-signed yet, so SmartScreen may
stop it the first time: choose More info, then Run anyway.

GroveShell checks for a new release about once a day and offers it under
Settings > About, where you can also check by hand. Installing an update
restarts GroveShell. Uninstall it from Settings > Apps like any other app.

## Activities and workspaces

Tap the Windows key to open Activities. It shows a live preview of each
window on the current workspace, workspace thumbnails above, a search field,
and a dock with pinned and running apps. Click a preview to focus it, type to
search, or drag a preview to another workspace.

![Dragging a window to another workspace](media/workspace-drag.png)

Each monitor has its own workspaces, and the last one is always empty. When
you connect or disconnect a monitor, the affected windows move to a
workspace you can reach.

Activities opens from the desktop as it is: the desktop shrinks into its
card, windows move into the grid, the dock slides up, and the thumbnail
strip drops in. You can stop and reverse it halfway.

A three- or four-finger swipe on a precision touchpad drives that motion
directly and settles when you lift; a flick carries on with momentum.
Swiping sideways switches workspace. A two-finger scroll or the mouse wheel
over the desktop does the same, less precisely. While GroveShell runs,
Windows' own three- and four-finger swipes are set to "Nothing", and quitting
restores your setting. Turning GroveShell's swipes off under Settings > Input
leaves Windows' swipes alone.

## The dock

The dock sits in Activities, and can also stay on the desktop or auto-hide.
Clicking an app with several windows shows a preview of each to pick from,
and resting the pointer on its icon does the same. Scrolling over an icon
moves through that app's windows, and a middle-click opens a new one. Click
File Explorer once and your Quick access folders fan out of it; double-click
it to open Explorer.

On the desktop the dock does more. Clicking the app in front minimizes it.
Windows minimize into their app's icon with a genie or a plain shrink, and
come back out of it when the dock restores them. Icons bounce while an app
starts and when it asks for attention. Files dropped on an icon open in that
app. The Downloads stack and the Recycle Bin sit at the end. In auto-hide
mode, intellihide can keep the dock up until a window covers it.

Every one of these can be switched off under Settings > Dock.

New app windows open on the current workspace of the display under the
pointer. GroveShell remembers that destination for launches from the dock
and search. Dragging a shortcut onto a workspace overrides it. An app that
reuses an existing window keeps its position.

Choosing a running window from the dock switches workspaces on the display
that owns it. A brief accent outline identifies the window when focus moves
across displays or workspaces. Reduced motion skips the slide and outline.

## Top bar

Every monitor's bar has an Activities button and workspace indicators. The
primary bar also has the clock and calendar, the notification area, and the
status pill that opens the control center.

![The calendar flyout](media/calendar.png)

### Windows notifications

Click the clock to see recent Windows notifications below the calendar.
If prompted, click **Allow notification access** and approve the Windows
request. Scroll to see older entries. The list refreshes while the calendar
is open and is discarded on close. Use **Win+N** for actions or when Windows
doesn't grant access.

GroveShell tries to center native banners below the primary clock while the
calendar is closed. Windows controls the banners and may keep its usual
placement on some builds or in unrecognized display languages.

### Control center

Toggles for Wi-Fi, Bluetooth, dark style, and airplane mode show their state
or the connected network. The arrow on a toggle opens its page: the Wi-Fi
network list, Bluetooth pairing, appearance, or Windows airplane mode. Below
them are a brightness slider (on displays Windows can dim) and a volume
slider, a media card with playback controls while something is playing, and
a footer with battery status and settings, lock, and power buttons. The panel
is only as tall as the page it shows.

![The control center](media/control-center.png)

Saved Wi-Fi networks connect from the list. New networks and their passwords
go through Windows' own connection UI; GroveShell does not store Wi-Fi
passwords.

Tab moves between controls, Enter or Space activates one, the arrow keys
adjust a focused slider, and Escape goes back from a page or closes the
panel.

### Notification area

GroveShell hosts the notification area while it runs, so the bar shows each
application's real tray icon and passes clicks, double clicks, and right
clicks to it. It shows the icons switched on under Windows Settings >
Personalisation > Taskbar > Other system tray icons; the chevron opens the
rest. Every icon message is also passed on to Explorer, so its tray is intact
when GroveShell quits. See
[ADR-011](docs/adr/0011-host-the-notification-area.md).

## Settings

The settings button in the control center opens settings for bar height, the
dock, the overview, input, and accessibility. The dock can appear only in the
overview, stay on the desktop, or auto-hide. Changes apply while GroveShell
runs. The Home page shows whether the shell's processes are running and has a
Quit button that stops the shell and restores the Windows taskbar and Start
menu. About shows the version, checks for updates, and links to the project.

In **Settings > Appearance**, adjust transparency and gloss separately.
The top bar, Control Center, calendar, and dock share these values. Turn on
**Customize transparency and gloss** in any panel to give it its own values.
Turn it off to follow the shared settings again. **Reset** clears custom
values and restores the default blur switches.

Transparency controls the panel tint. At 100% the tint disappears, while
gloss and Windows Acrylic can still show. Turn off blur for a clear view of
the desktop. The dock uses tint and gloss only. High contrast and the GDI
fallback keep backgrounds opaque. Activities has its own wallpaper blur.

GroveShell follows the Windows accent color and supports high contrast,
reduced motion, and per-monitor DPI scaling. Compatibility rules can exclude
apps from workspace management; the
[compatibility notes](docs/compatibility.md) list the tested configurations
and the hardware checks still to do.

## Keyboard and mouse

| Action | Shortcut |
| --- | --- |
| Open or close Activities | Tap the Windows key |
| Switch workspace on the focused monitor | Ctrl + Alt + Left / Right |
| Move the focused window to another workspace | Ctrl + Alt + Shift + Left / Right |
| Move a window | Windows key + left-drag |
| Resize a window | Windows key + right-drag |
| Search apps and windows | Type in Activities. Spaces are optional in app names (e.g. `F1Insights` finds F1 Insights Hub). Enter opens the top result |
| Open Activities with the mouse | Click Activities or use the top-left hot corner |
| Open or close Activities on a touchpad | Three- or four-finger swipe up / down |
| Switch workspace on a touchpad | Three- or four-finger swipe left / right |
| Open or switch to the first to ninth dock app | Windows key + 1 to 9 |

## Build and run

You need Windows 11 x64 and Rust stable with the MSVC toolchain, plus the
Windows SDK and the Visual Studio C++ build tools.

```powershell
cargo build --workspace
cargo test --workspace
.\scripts\dev-start.ps1
```

`dev-start.ps1` builds the workspace, starts the watchdog, host, and UI in
the background, and shows a dashboard with process status and a graceful
shutdown command. Shut down that way to restore the taskbar, work areas, and
parked windows.

## Recovery and diagnostics

If the shell stops responding, run:

```powershell
.\scripts\recover.ps1
```

It stops GroveShell's processes and makes sure Explorer is running, without
needing a working GroveShell binary.

While GroveShell runs, the taskbar is hidden and set to auto-hide, the top
of each screen is kept free for the bar, windows on other workspaces are
parked off screen, and Windows' three- and four-finger swipes are off. With
the dock's minimize effect on, Windows' own minimize animation is off too.
Quitting restores all of it; if your swipes were on, Explorer restarts once
so Windows uses them again. If the UI crashes or is killed, the watchdog
restores them within a few seconds.

If something still looks wrong, open **GroveShell Recovery** from the Start
menu (or run `groveshell-cli doctor`), or Settings > Recovery. It checks each
of those settings, marks what GroveShell left behind, and restores everything
or one item at a time. Settings that might be your own choice, such as
auto-hide with no record of GroveShell turning it on, are only restored when
you pick them. Starting GroveShell again re-applies what it needs, so
restoring is always safe.

The host and watchdog monitor process health. Rotating logs go to
`%LOCALAPPDATA%\GroveShell\logs\`. The CLI has `ping`, `shutdown`,
`list-windows`, `list-monitors`, and `diagnostics`, which can redact window
titles. Telemetry is off by default.

## Current limitations

- Workspace assignments do not persist across restarts.
- The airplane mode toggle switches the available radios together. It is not
  Windows' airplane-mode flag; its page opens the actual Windows setting.
- Night Light and Do Not Disturb are not integrated controls.
- Network, volume, and battery are GroveShell's own indicators. Windows 11
  draws its versions inside Explorer, where they cannot be hosted.
- Touchpad swipes need a precision touchpad. Whether Windows stops running
  its own swipes straight away or only after the next sign-in varies by
  build, and has not been confirmed on hardware.
- Wi-Fi enumeration can require Windows location permission. If it is
  denied, the panel still gives access to Windows' network UI.
- Testing with Narrator, on mixed-monitor hardware, and over long sessions
  is not finished. Painted controls do not yet expose a complete UI
  Automation tree.

## Development

[CONTRIBUTING.md](CONTRIBUTING.md) covers how to contribute.
[The design document](docs/PROJECT_PLAN.md) describes the architecture and
future work, and the [architecture decisions](docs/adr/) record the
reasoning behind it.

GroveShell takes workflow inspiration from GNOME Shell, using no GNOME code,
assets, or branding. It is not affiliated with or endorsed by the GNOME
Foundation. Interface icons are from [Lucide](https://lucide.dev), with their
license in `crates/ui-kit/resources/icons/NOTICE.md`.

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
