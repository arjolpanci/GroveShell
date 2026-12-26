# GroveShell

GroveShell is an experimental desktop shell for Windows 11. It replaces the
taskbar with a top bar and a dock, and gives each monitor its own workspaces.
Explorer keeps running, so quitting GroveShell brings the taskbar back.

[Download for Windows 11 x64](https://github.com/arjolpanci/GroveShell/releases/latest) · [Recovery](#recovery) · [Build from source](#build-from-source)

## Activities

Tap the **Windows key** to see your open windows. Click a preview to switch
to it, or drag it to a workspace at the top. The last workspace is always
empty so you have somewhere to start.

![Activities with window previews, workspace thumbnails and the dock](media/activities-overview.png)

Type to search apps, windows, settings and files. Try `explorer` for
**File Explorer**, `vs code` for **Visual Studio Code**, or `docker` and
`desktop` for **Docker Desktop**. Search also recognizes a single typo
in longer app words, such as `dokcer`. Press **Enter** to open the top
result.

![Searching for explorer in Activities](media/search.png)

## Dock

Keep the dock on your desktop, let it hide automatically, or show it only
in Activities. Scroll over an app to cycle through its windows. Middle-click
to open another one.

Right-click an app on either dock for its Windows Jump List. Depending on
the app, you may see tasks such as opening a private window, recent files,
or custom shortcuts. GroveShell also shows dock and window commands when
available. If Windows cannot provide the list, these commands still work.

When an app has more windows than fit in the preview panel, use
**Previous** and **Next** or scroll over the previews. After clicking
the app to open the panel, **Page Up** and **Page Down** also work.

Click the active app to minimize it. To see the window fold into its icon,
choose **genie** under **Settings → Dock → Minimize effect**.

![Zen Browser folding into its dock icon with the Genie effect](media/genie.gif)

## Top bar

By default, the clock and Control Center appear on every monitor. To keep
them on your main monitor only, open **Settings → Appearance → Top bar**
and turn off **Clock and Control Center on all monitors**.

The clock uses your Windows short date format. Turn off **Show date beside
clock** in the same section for a time-only display.

Click the clock for the calendar and recent notifications. Choose **Show
more** or scroll over the list to see older items. Click a notification to
open its app. **×** dismisses one notification, and **Clear all** clears
Windows Notification Center. Use **Win + N** for actions such as replies.

The clock shows a small app icon beside each notification sender, or a bell
when Windows has no icon for the app.

With notification access, new banners slide down below the main clock.
Hover to keep a banner open. Click **×** to hide just the banner, or click
the message to open its app. Alerts from the same app share a banner
while queued. Click a grouped banner to see the individual messages in
the clock's notification history. Edits refresh the banner in place.
Closing a banner leaves its notifications in Windows history.

GroveShell learns senders from Windows notification history. Windows may
show an app's first banner. GroveShell skips that alert and only takes over
later banners if it can save and verify the app's Windows banner preference.
Apps with banners turned off stay off. Windows handles alerts during Do Not
Disturb and when access is unavailable. Quitting restores the saved settings.
After an interrupted shutdown, **Settings → Recovery** can restore them too.

With multiple keyboard layouts installed, click the language code next to
the status icons to choose a layout for the focused app.

Click the status icons to open Control Center for Wi-Fi, Bluetooth,
brightness and volume. The chevron opens the rest of the system tray.

Select a network under **Wi-Fi** to connect. For a new WPA2/WPA3 Personal
network with AES, enter the password and check **Connect automatically**
to let Windows save the network for your account after a successful
connection confirmed within 20 seconds. A later connection stays
temporary. Leave it unchecked for a one-time connection. New open
networks connect once. Use **All networks** for Windows setup, including
enterprise sign-in. Once connected, choose **Open login in browser** if the
venue requires a second sign-in. The button shows the connected
network's name and stays hidden during a switch.

<p align="center">
  <img src="media/calendar.png" width="42%" alt="Calendar with recent Windows notifications">
  <img src="media/control-center.png" width="48%" alt="Control Center with network toggles, brightness, volume and battery status">
</p>

## Install and customize

Run `GroveShell-Setup-<version>.exe` from the [latest release](https://github.com/arjolpanci/GroveShell/releases/latest).
The installer is unsigned and requires administrator rights.

Click the gear in Control Center to open **Settings**. Adjust transparency
and gloss in **Appearance**, turn on reduced motion in **Activities**,
or check for updates in **About**.

Under **Settings → Appearance → Scaling**, **Auto** follows each monitor's
Windows scale. Turn it off to adjust the dock, Activities and search from
80% to 150% of that scale. Turning Auto back on restores Windows scaling.

Choose **Home → Quit** to restore the Windows taskbar, windows and gestures.
Workspace assignments reset when you quit.

![GroveShell Settings showing startup, process status and the Quit button](media/settings.png)

## Shortcuts

| Action | Shortcut |
| --- | --- |
| Switch workspace | Ctrl + Alt + ← / → |
| Move a window to another workspace | Ctrl + Alt + Shift + ← / → |
| Next or previous keyboard layout | Windows + Space or Windows + Shift + Space |
| Start a screen snip | Windows + Shift + S |
| Close the focused window | Windows + Q |
| Move a window | Windows + left-drag |
| Resize a window | Windows + right-drag |
| Open a dock app | Windows + 1–9 |

Windows + Q works when the Activities modifier is Super. Turn it off in **Settings → Input**.

On a precision touchpad, swipe up or down with three or four fingers for
Activities, or sideways to switch workspaces. To keep Windows gestures,
turn off swipes in **Settings → Input**.

## Compatibility

GroveShell runs without administrator privileges. Apps running as
administrator may appear in Activities even when GroveShell cannot move
or resize them. If a launcher or overlay should stay on every workspace,
add it to the ignore list in the `[compatibility]` section of your configuration.

## Recovery

If GroveShell stops responding, the watchdog should restore your desktop
within a few seconds. If the taskbar or windows are still missing, open
**GroveShell Recovery** from Start or run `groveshell-cli doctor`.
From a source checkout, run `.\scripts\recover.ps1`.

## Build from source

Install stable Rust with the MSVC toolchain, Visual Studio C++ Build Tools
and the Windows SDK.

```powershell
cargo build --workspace
cargo test --workspace
.\scripts\dev-start.ps1
```

## Contributing

Start with the [contributor guide](CONTRIBUTING.md) for the development
dashboard, desktop recovery checks and commit sign-off. For bug reports,
include your Windows build, GroveShell version and steps to reproduce.

GroveShell is inspired by GNOME Shell and uses [Lucide icons](crates/ui-kit/resources/icons/NOTICE.md).
The code is available under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
