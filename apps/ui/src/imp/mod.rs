//! Process bootstrap (`main`) and the shared `wndproc` that dispatches
//! every window message to the right module. See the crate-level doc
//! comment in `main.rs` for the overall shell design.

mod app_icons;
mod app_identity;
mod bar;
mod bar_gpu;
mod brightness;
mod calendar;
mod close_button;
/// The design tokens live in the shared kit now (`apps/settings` draws
/// from the same ones). Re-exported under the name every module in this
/// binary already calls them by, so `super::design::color::text()` keeps
/// resolving.
pub(crate) use groveshell_ui_kit::design;
mod desktop_capture;
mod desktop_dock;
mod dock;
mod jump_list;
mod keyboard_layout;
mod dock_pins;
mod dock_bounce;
mod dock_drop;
mod dock_extras;
mod dock_fan;
mod dock_popover;
mod flyout;
mod frame_clock;
pub(crate) use groveshell_ui_kit::{canvas, gpu};
mod hotplug;
mod last_seen;
mod image;
mod media;
pub(crate) use groveshell_ui_kit::glyph;
pub(crate) use groveshell_ui_kit::icons;
mod monitors;
mod monitor_workspaces;
mod movesize;
mod overview;
mod gestures;
mod fullscreen;
mod genie;
mod overview_layout;
mod overview_gpu;
mod pending_launch;
mod placement;
mod quick_access;
mod quick_settings;
mod qs_layout;
mod control_state;
mod devices;
mod radios;
mod search;
mod session_menu;
mod state;
mod taskbar;
mod thumbnails;
mod theme;
mod glass;
mod notifications;
mod tray;
mod tray_icons;
mod tray_overflow;
mod tooltips;
mod touchpad;
mod util;
mod wifi;
mod workspaces;

use std::ffi::c_void;
use std::time::Duration;

use groveshell_common::{Error, Result};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, InvalidateRect,
    SetWindowRgn, RGN_OR,
};
use windows::Win32::Graphics::GdiPlus::{GdiplusStartup, GdiplusStartupInput};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::MK_LBUTTON;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RIGHT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use groveshell_window_model::registry::WindowRegistry;
use groveshell_window_model::workspace::WorkspaceTracker;

use bar::{
    note_popup_click_dismissed, on_bar_click, on_bar_hover, on_bar_mouse_leave, paint_bar,
    register_appbar, unregister_appbar, BarRegion, QS_LABEL_MARGIN,
};
use calendar::{hide_calendar, paint_calendar, CAL_HEIGHT, CAL_WIDTH};
use monitors::{enumerate_monitors, monitor_index_for_center};
use movesize::{
    check_hot_corners, install_move_size_hooks, on_drag_timer, uninstall_move_size_hooks,
    DRAG_TIMER_ID, HOTCORNER_INTERVAL_MS, HOTCORNER_TIMER_ID,
};
use overview::{
    close_overview, on_animation_tick, on_overview_arrow, on_overview_capture_lost,
    on_overview_char, on_overview_drag_end, on_overview_drag_move, on_overview_drag_start,
    on_overview_hover, on_overview_right_click, paint_overview,
};
use quick_settings::{
    hide_quick_settings, on_quick_settings_mouse_down, on_quick_settings_mouse_move,
    on_quick_settings_mouse_up, paint_quick_settings, QS_MAX_HEIGHT, QS_WIDTH,
};
use state::{
    role_of, scaled, AppState, BarWindow, Role, ANIM_TIMER_ID, BAR_CORNER_RADIUS, BAR_HEIGHT,
    CLOCK_TIMER_ID, STATE,
};
use taskbar::{
    claim_work_areas, restore_work_areas, set_taskbar_appbar_state, set_taskbar_windows_visible,
    set_windows_taskbar_visible, ORIGINAL_WORK_AREAS,
};
use workspaces::{
    install_win_event_hooks, move_focused_window_relative, on_window_sync_timer,
    switch_workspace_relative, uninstall_win_event_hooks, unpark_window, HOTKEY_MOVE_WIN_NEXT,
    HOTKEY_MOVE_WIN_PREV, HOTKEY_WS_NEXT, HOTKEY_WS_PREV, SYNC_TIMER_ID,
};

/// Not exposed by this version of the `windows` crate's
/// `WindowsAndMessaging` module under this name; the value itself
/// (`0x02A3`) is a stable, decades-old Win32 constant.
const WM_MOUSELEAVE: u32 = 0x02A3;

pub fn main() -> Result<()> {
    // SAFETY: must run before any window is created or any DPI-
    // sensitive API is called (GetWindowRect, GetSystemMetrics,
    // EnumDisplayMonitors, DWM window attributes, ...) — this is the
    // very first thing `main` does. Without it, Windows silently
    // "DPI-virtualizes" coordinates for this process, and different
    // APIs virtualize inconsistently: `DwmGetWindowAttribute`'s
    // extended frame bounds come back in true physical pixels
    // regardless, while a plain `GetWindowRect` from a DPI-unaware
    // process gets scaled to look like 96 DPI. On a single monitor
    // both just happen to agree; on a mixed-DPI multi-monitor setup
    // they don't, and window-model's rect for anything on the
    // non-100%-scaled monitor comes out the wrong size/position
    // relative to everything else this process computes — this was
    // reproduced directly (a window measuring ~1129x635 via
    // `GetWindowRect` reported as ~2236x1259 here, matching a 200%
    // scale factor exactly) before adding this call.
    let _ = unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    };

    let _log_guard = groveshell_common::logging::init("ui")?;
    tracing::info!("groveshell-ui starting");
    let startup = std::time::Instant::now();

    let config_path = groveshell_common::paths::data_dir()?.join("config.toml");
    let config = groveshell_config::load_or_default(&config_path);
    tracing::info!(?config, "configuration loaded");
    state::set_animation_config(config.appearance.animation_scale, config.appearance.reduced_motion);
    state::set_dock_config(config.appearance.dock_icon_size as i32, &config.appearance.dock_alignment);
    state::set_dock_features(&config.dock);
    state::set_bar_height_config(config.appearance.top_bar_height as i32);
    glass::configure(&config.appearance);
    state::set_compat_a11y_config(config.appearance.high_contrast, &config.compatibility.ignore);
    state::set_overview_appearance(config.appearance.overview_blur, &config.appearance.dock_mode);
    design::color::refresh_accent();
    design::color::refresh_theme();

    std::thread::spawn(config_reload_listener);

    let _job = groveshell_common::jobobject::ShellJob::create_and_join()?;
    tracing::info!("joined shell job object");

    // SAFETY: called once, early, on the same single thread that makes
    // every other COM call in this process (volume control).
    // Initialization failure just means volume control degrades to
    // "unavailable" via the `Option`-returning helpers below — it's not
    // fatal to the rest of the shell.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

    // SAFETY: must run once, before any other `Gdip*` call — used to
    // draw the real wallpaper into overview cards (`draw_wallpaper_into`).
    // Never shut down: this process only ever exits via `PostQuitMessage`
    // and normal process teardown, same as the window classes registered
    // below are never unregistered.
    let mut gdiplus_token: usize = 0;
    let gdiplus_input = GdiplusStartupInput {
        GdiplusVersion: 1,
        ..Default::default()
    };
    let _ = unsafe { GdiplusStartup(&mut gdiplus_token, &gdiplus_input, std::ptr::null_mut()) };

    // Decided once, here, before any window exists — see gpu.rs. Every
    // later GPU-path call site just checks `gpu::is_enabled()`; this is
    // never retried or re-evaluated.
    gpu::init();

    // Must run before the first overview's dock is built.
    dock::init_pinned_list();

    // Windows keeps acting on its own three- and four-finger swipes until
    // Explorer restarts after they are switched off (measured: with both
    // settings at "Nothing", Task View still answered every swipe). So
    // they are switched off here, and Explorer restarted if that changed
    // anything, before any window of ours exists or the taskbar is taken
    // over below: restarting Explorer under a running shell would fight it
    // for the taskbar and the work area. Once they are off this costs
    // nothing; the restart only happens when they were on.
    if config.input.touchpad_gestures && touchpad::present() && groveshell_common::touchpad_gestures::suppress().changed {
        groveshell_common::explorer::restart();
    }

    // SAFETY: every Win32 call below either has a call-site safety
    // comment or is a plain value/query with no aliasing or lifetime
    // requirements (e.g. `GetSystemMetrics`).
    unsafe {
        let hinstance = GetModuleHandleW(None).map_err(Error::Windows)?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(hinstance.0);

        register_class(hinstance, w!("GroveShellBar"), Some(wndproc), NULL_BRUSH_SENTINEL)?;
        register_class(
            hinstance,
            w!("GroveShellOverview"),
            Some(wndproc),
            0x00141418,
        )?;
        register_class(
            hinstance,
            w!("GroveShellCalendar"),
            Some(wndproc),
            0x00303030,
        )?;
        register_class(
            hinstance,
            w!("GroveShellQuickSettings"),
            Some(wndproc),
            0x00303030,
        )?;
        // Null background brush: the dock window is taller than its panel
        // (headroom for the magnified icons) and paints only the panel onto
        // a DirectComposition surface, leaving the rest transparent — an
        // opaque class brush would fill the headroom with a dark box.
        register_class(
            hinstance,
            w!("GroveShellDock"),
            Some(wndproc),
            NULL_BRUSH_SENTINEL,
        )?;

        // One bar per monitor (Phase 4). WS_EX_TOOLWINDOW keeps each
        // out of the taskbar/alt-tab and (as a side effect) out of its
        // own Activities listing, since `window-model::snapshot`
        // excludes tool windows. WS_EX_NOACTIVATE means clicking
        // anything on a bar never makes it the foreground window —
        // without it, `GetForegroundWindow()` when opening a flyout
        // would see the bar itself instead of whatever app the user
        // was actually using, breaking "restore focus on cancel."
        // Self-heal from a previous run that died without restoring
        // the taskbar (hard kill, crash): if it's hidden right now,
        // bring it back — and give Explorer a moment to re-reserve its
        // strip — *before* capturing "original" work areas below, or
        // this run would capture (and later dutifully restore) the
        // broken state.
        if let Some(tray) = tray_icons::explorer_tray() {
            if !IsWindowVisible(tray).as_bool() {
                set_taskbar_appbar_state(0);
                set_taskbar_windows_visible(true);
                std::thread::sleep(Duration::from_millis(300));
            }
        }

        let monitors = enumerate_monitors();
        monitors::set_overview_scale(&config.appearance);
        monitors::set_layout_displays(&monitors);
        let mut bars = Vec::new();
        for monitor in &monitors {
            let width = monitor.rect.right - monitor.rect.left;
            let bar_height = scaled(config.appearance.top_bar_height as i32, monitor.dpi);
            let (bar_hwnd, bar_gpu) = bar_gpu::create_bar_window(
                hinstance,
                monitor.rect.left,
                monitor.rect.top,
                width,
                bar_height,
            )
            .map_err(Error::Windows)?;

            // Register this bar as a top-edge AppBar (the same
            // mechanism the Windows taskbar uses) so it reserves its
            // strip of *its own monitor's* work area — the AppBar API
            // has been monitor-aware since Windows 8, determined by
            // which monitor the given rect falls on.
            let bar_rect =
                register_appbar(bar_hwnd, monitor.rect.left, monitor.rect.top, width, bar_height);
            let _ = MoveWindow(
                bar_hwnd,
                bar_rect.left,
                bar_rect.top,
                bar_rect.right - bar_rect.left,
                bar_rect.bottom - bar_rect.top,
                true,
            );

            // Round only the bar's *bottom* two corners: the window
            // region is a fully rounded rect unioned with a square
            // strip covering the top edge. `SetWindowRgn` takes
            // ownership of the region on success.
            let radius = scaled(BAR_CORNER_RADIUS, monitor.dpi);
            let region_w = bar_rect.right - bar_rect.left;
            let region_h = bar_rect.bottom - bar_rect.top;
            let region = CreateRoundRectRgn(0, 0, region_w + 1, region_h + 1, radius * 2, radius * 2);
            let top_square = CreateRectRgn(0, 0, region_w + 1, (region_h - radius).max(0));
            CombineRgn(region, region, top_square, RGN_OR);
            let _ = DeleteObject(top_square);
            SetWindowRgn(bar_hwnd, region, true);

            bars.push(BarWindow {
                hwnd: bar_hwnd,
                gpu: bar_gpu,
                rect: bar_rect,
                is_primary: monitor.is_primary,
                monitor: monitor.device_name.clone(),
            });
        }

        let primary = bars.iter().find(|b| b.is_primary).unwrap_or(&bars[0]);
        let primary_bar_hwnd = primary.hwnd;
        let primary_bar_rect = primary.rect;

        // One Activities overview per monitor now, sized to that monitor's
        // own rect (not the virtual screen) — see the design doc §D. Created
        // eagerly at startup (not lazily) since there's no live-resize path
        // for an already-open overview window yet; lazy creation is only
        // needed for hotplug (Task 10), which creates one on demand there.
        let mut overviews: std::collections::HashMap<String, overview::OverviewInstance> =
            std::collections::HashMap::new();
        for monitor in &monitors {
            let width = monitor.rect.right - monitor.rect.left;
            let height = monitor.rect.bottom - monitor.rect.top;
            // Which style the overview takes, and why, lives in
            // `overview_gpu::overview_ex_style`'s doc comment. The short
            // version: composed means no redirection bitmap, and a
            // per-window DirectComposition failure after the process-wide
            // check has to rebuild the window opaque or the overview is
            // invisible rather than merely slow.
            let translucent = gpu::is_enabled();
            let create_overview = |translucent: bool| {
                CreateWindowExW(
                    overview_gpu::overview_ex_style(translucent),
                    w!("GroveShellOverview"),
                    w!("GroveShell Activities"),
                    WS_POPUP,
                    monitor.rect.left,
                    monitor.rect.top,
                    width,
                    height,
                    None,
                    None,
                    hinstance,
                    None,
                )
            };
            let overview_hwnd = create_overview(translucent).map_err(Error::Windows)?;
            // `DwmEnableBlurBehindWindow` must run *after* `OverviewInstance::new`
            // (which creates the DirectComposition target via
            // `overview_gpu::create`), and only when blur is actually
            // wanted: calling it at all — even with `enabled: false`,
            // which should be a no-op — appears to mark the window as
            // DWM-composed, which makes `CreateTargetForHwnd` fail with
            // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` just like
            // `WS_EX_LAYERED` does above, silently forcing the slow GDI
            // fallback for every overview even with blur off (confirmed
            // live: this was happening on every run regardless of the
            // `overview_blur` setting, which defaults to `false`). A
            // freshly created window has nothing to disable, so there's
            // no need to call this at all when blur starts off; the live
            // `WM_APP_CONFIG_RELOADED` path still needs to handle both
            // enabling and disabling blur on an already-running window.
            let mut overview_hwnd = overview_hwnd;
            let mut instance = overview::OverviewInstance::new(overview_hwnd, width, height);
            if translucent && instance.gpu.is_none() {
                // A per-window DirectComposition failure after the global
                // check is real — this window hit
                // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` for months.
                // Rebuild it with a redirection bitmap so the GDI painter
                // has something to paint into, rather than leaving an
                // invisible overview. Same recovery as `desktop_dock`.
                tracing::warn!(
                    monitor = %monitor.device_name,
                    "overview DirectComposition surface failed; rebuilding the window opaque"
                );
                // SAFETY (inherited from the enclosing block): `overview_hwnd`
                // was created just above and has no outstanding references yet.
                let _ = DestroyWindow(overview_hwnd);
                overview_hwnd = create_overview(false).map_err(Error::Windows)?;
                instance = overview::OverviewInstance::new(overview_hwnd, width, height);
            }
            // Warm the backdrop now, while nothing is waiting on it. It
            // is a full-window blurred wallpaper and costs ~62ms, which
            // was otherwise paid on the first Activities press and made
            // the first open feel slow in a way later ones did not.
            if let Some(gpu) = instance.gpu.as_ref() {
                overview_gpu::paint_backdrop_once(gpu);
            }
            // Warm the card-sized wallpaper too. It is scaled on demand
            // and cached by size, so paying for it here keeps it off the
            // first Activities press.
            let (card_rect, _) = overview::card_layout(&monitor.device_name);
            let _ = overview::wallpaper_hbitmap_for(&monitor.device_name, card_rect);
            overviews.insert(monitor.device_name.clone(), instance);
            // The overview backdrop blur is rendered by us now (a blurred,
            // dimmed wallpaper drawn onto the GPU root surface — see
            // `overview_gpu::paint_backdrop`), driven by the
            // `overview_blur` config flag. We deliberately do *not* call
            // `DwmEnableBlurBehindWindow` here: per the note above it marks
            // the window DWM-composed and forces the slow GDI fallback,
            // which is the opposite of what we want.
        }

        // Calendar + notifications flyout, centered under the primary
        // bar's clock label, clamped so it never runs off that
        // monitor's edges.
        // Both flyouts size their windows in physical pixels, so every
        // logical measurement is scaled for the primary monitor. The
        // calendar used to skip this and drew at half size on a 200%
        // display.
        //
        // Taken from the enumerated monitor, not `GetDpiForWindow` on
        // the bar: this early in startup that call answers 96 even on a
        // 200% monitor, which silently halves every flyout sized from it.
        let primary_dpi = monitors
            .iter()
            .find(|m| m.is_primary)
            .map(|m| m.dpi)
            .unwrap_or(96)
            .max(96);
        let cal = flyout::Panel::Calendar.bounds(primary_bar_rect, primary_dpi);
        let (calendar_x, cal_width, cal_height) = (cal.left, cal.right - cal.left, cal.bottom - cal.top);
        // `WS_EX_NOREDIRECTIONBITMAP` drops the window's opaque GDI
        // redirection surface, which is what lets DirectComposition content
        // composite to the desktop with its alpha intact and the DWM
        // Acrylic backdrop show through (spec §3). Without it the
        // redirection bitmap is painted over the material and the window
        // is opaque no matter what the backdrop attribute says.
        //
        // It is only safe on the GPU path: a window with no redirection
        // bitmap cannot be painted by GDI at all, so if DirectComposition
        // is unavailable the window would be invisible rather than merely
        // un-translucent. The style is therefore gated on `gpu::is_enabled`,
        // and the per-window surface is verified below.
        let calendar_translucent = gpu::is_enabled();
        let calendar_ex_style = |translucent: bool| {
            if translucent {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP
            } else {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW
            }
        };
        let make_calendar = |translucent: bool| {
            CreateWindowExW(
                calendar_ex_style(translucent),
                w!("GroveShellCalendar"),
                w!("GroveShell Calendar"),
                WS_POPUP,
                calendar_x,
                primary_bar_rect.bottom,
                cal_width,
                cal_height,
                None,
                None,
                hinstance,
                None,
            )
            .map_err(Error::Windows)
        };
        let mut calendar_hwnd = make_calendar(calendar_translucent)?;
        let mut calendar_gpu = gpu::create_surface(calendar_hwnd, cal_width, cal_height);

        // The process-wide GPU check above can still be followed by a
        // per-window failure (the overview has hit
        // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` since 2026-07-30).
        // Without a redirection bitmap that would leave an invisible
        // calendar, so rebuild the window opaque and take the GDI path.
        if calendar_translucent && calendar_gpu.is_none() {
            tracing::warn!(
                "calendar DirectComposition surface failed; rebuilding the window                  opaque so it stays visible on the GDI path"
            );
            let _ = DestroyWindow(calendar_hwnd);
            calendar_hwnd = make_calendar(false)?;
            calendar_gpu = gpu::create_surface(calendar_hwnd, cal_width, cal_height);
        }
        // Nothing reads a translucency flag any more: which `Canvas`
        // backend the paint path picks already encodes it.

        // Quick Settings flyout, right-aligned under the primary bar's
        // right label. `QS_WIDTH`/`QS_MAX_HEIGHT` are 96-DPI values that
        // `qs_layout` scales internally, so the window is created at that
        // same scaled size. It is created at the tallest any page can be,
        // and so is its surface; `quick_settings` then sizes the window
        // to the current page, and the window bounds clip the rest.
        let qs = flyout::Panel::ControlCenter.bounds(primary_bar_rect, primary_dpi);
        let (qs_x, qs_width, qs_height) = (qs.left, qs.right - qs.left, qs.bottom - qs.top);
        // Deliberately NOT layered: `WS_EX_LAYERED` blocks the Windows 11
        // backdrop material. The color-key shaping and alpha fade it used
        // to carry are replaced by DWM-drawn round corners and the
        // dropdown reveal, neither of which needs per-pixel alpha.
        //
        // `WS_EX_NOREDIRECTIONBITMAP` additionally drops the opaque GDI
        // redirection bitmap so the Acrylic can reach the screen, and is
        // gated on the GPU path then re-checked: without that bitmap GDI
        // cannot paint the window at all, so a panel that failed to get a
        // surface is rebuilt opaque rather than left invisible.
        let qs_translucent = bar_gpu::available();
        let make_qs = |translucent: bool| {
            let ex = if translucent {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP
            } else {
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW
            };
            CreateWindowExW(
                ex,
                w!("GroveShellQuickSettings"),
                w!("GroveShell Quick Settings"),
                WS_POPUP,
                qs_x,
                primary_bar_rect.bottom,
                qs_width,
                qs_height,
                None,
                None,
                hinstance,
                None,
            )
            .map_err(Error::Windows)
        };
        let mut quick_settings_hwnd = make_qs(qs_translucent)?;
        let mut quick_settings_gpu = if qs_translucent {
            gpu::create_surface(quick_settings_hwnd, qs_width, qs_height)
        } else {
            None
        };
        if qs_translucent && quick_settings_gpu.is_none() {
            tracing::warn!("quick settings surface failed; rebuilding the window opaque");
            let _ = DestroyWindow(quick_settings_hwnd);
            quick_settings_hwnd = make_qs(false)?;
            quick_settings_gpu = None;
        }
        // Acrylic plus DWM-drawn round corners and shadow on both flyouts
        // (spec §3). No legacy fallback here: before this, flyouts had no
        // material at all, so an older Windows simply keeps the painted
        // card and the software corner/shadow it already had.
        apply_surface_material(calendar_hwnd, design::material::Surface::Flyout);
        apply_surface_material(quick_settings_hwnd, design::material::Surface::Flyout);
        disable_native_transitions(quick_settings_hwnd);

        let bar_hwnds: Vec<HWND> = bars.iter().map(|b| b.hwnd).collect();

        // One pinned workspace per currently-connected monitor, ordered
        // left-to-right by real screen position, with the primary
        // monitor's slot starting as current — see the module docs.
        // Seed each with whatever windows are already on that monitor
        // right now so a fresh launch doesn't show every open window
        // crammed onto workspace 0.
        let mut workspaces = monitor_workspaces::MonitorWorkspaces::new();
        for monitor in &monitors {
            workspaces.insert_monitor(
                monitor.device_name.clone(),
                WorkspaceTracker::with_monitor_workspaces(1, 0),
            );
        }
        let mut window_registry = WindowRegistry::new();
        for window in state::filter_ignored(groveshell_window_model::snapshot()) {
            window_registry.observe(window.hwnd, window.pid);
            let center_x = (window.rect.left + window.rect.right) / 2;
            let center_y = (window.rect.top + window.rect.bottom) / 2;
            let target_monitor = monitor_index_for_center(&monitors, center_x, center_y)
                .and_then(|i| monitors.get(i))
                .or_else(|| monitors.iter().find(|m| m.is_primary))
                .map(|m| m.device_name.clone());
            if let Some(device_name) = target_monitor {
                if let Some(tracker) = workspaces.get_mut(&device_name) {
                    tracker.assign_to_index(window.hwnd, 0);
                }
            }
        }

        let primary_monitor = monitors.iter().find(|m| m.is_primary)
            .map(|m| m.device_name.clone())
            .unwrap_or_else(|| monitors[0].device_name.clone());

        state::set_primary_bar_hwnd(primary_bar_hwnd);
        dock_bounce::install_shell_hook();
        genie::sync_system_animation();
        genie::install_hook();
        STATE.with(|s| {
            *s.borrow_mut() = Some(AppState {
                bars,
                config,
                primary_bar_hwnd,
                primary_bar_rect,
                primary_monitor,
                calendar_hwnd,
                calendar_gpu,
                quick_settings_hwnd,
            quick_settings_gpu,
                calendar_open: false,
                quick_settings_open: false,
                previous_foreground: HWND(std::ptr::null_mut()),
                workspaces,
                overviews,
                window_registry,
                window_rects: std::collections::HashMap::new(),
                hovered_bar_region: None,
                docks: Vec::new(),
            });
        });

        // Paint before resolving dock shortcuts and icons.
        for hwnd in bar_hwnds {
            STATE.with(|s| {
                let state = s.borrow();
                let surface = state.as_ref()
                    .and_then(|st| st.bars.iter().find(|b| b.hwnd == hwnd))
                    .and_then(|bar| bar.gpu.as_ref());
                if let Some(surface) = surface {
                    let duration = design::motion::effective_ms(design::motion::BASE_MS);
                    gpu::enter(surface, -0.5 * surface.height() as f32, duration);
                }
            });
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            let _ = InvalidateRect(hwnd, None, true);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        }
        tracing::info!(ms = startup.elapsed().as_millis() as u64, "startup: bars painted");

        // Keep Explorer's taskbar available through fallible window
        // creation, wallpaper preparation and the first bar paint.
        ORIGINAL_WORK_AREAS.with(|w| *w.borrow_mut() = monitors.iter().map(|m| m.work).collect());
        tray_icons::prepare();
        set_windows_taskbar_visible(false);
        claim_work_areas(&monitors);
        tray_icons::attach_bar(primary_bar_hwnd, primary_bar_rect);

        // Persistent floating desktop docks — created only when the user
        // opted into it (`dock_mode = "always"` or `"autohide"`); the
        // default `"overview"` leaves `AppState.docks` empty. One per
        // monitor, each on its own monitor's work area.
        let dock_mode = state::dock_mode();
        if dock_mode != "overview" {
            let (icon_size, _) = state::dock_config();
            let mut docks = Vec::new();
            for monitor in &monitors {
                if let Some(dock) = desktop_dock::DockWindow::create(
                    hinstance,
                    monitor.rect,
                    monitors::overview_dpi(monitor.dpi),
                    icon_size,
                    &dock_mode,
                ) {
                    docks.push(dock);
                }
            }
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.docks = docks;
                }
            });
        }

        // Global workspace-switching hotkeys plus the clock and hot-
        // corner timers, all owned by whichever window is currently the
        // primary bar (delivered as `WM_HOTKEY`/`WM_TIMER` to it, since
        // it already has a message loop and outlives every flyout).
        // Re-run whenever hotplug promotes a new primary bar, since a
        // destroyed window silently drops everything it owned.
        fullscreen::update(&monitors, true);
        install_primary_bar_extras(primary_bar_hwnd);

        install_win_event_hooks();
        last_seen::start();
        install_move_size_hooks();
        // Where the mouse hook posts scroll events. The primary bar is
        // simply a window with a message loop that outlives every
        // flyout; `gestures::on_scroll` resolves the monitor itself from
        // the pointer, and sets the idle timer on that monitor's own
        // overview window.
        gestures::set_gesture_target(primary_bar_hwnd);
        let touchpad_gestures = STATE
            .with(|s| s.borrow().as_ref().map(|st| st.config.input.touchpad_gestures))
            .unwrap_or(true);
        apply_touchpad_gestures(primary_bar_hwnd, touchpad_gestures);
        // So the first Activities press already has the real desktop to
        // show, not the stand-in.
        search::apps::start(calendar_hwnd);
        CAPTURE_TARGET.with(|t| t.set(calendar_hwnd));
        request_desktop_capture();

        // The worker returns borrowed banner preferences after the loop,
        // outside WM_DESTROY and any re-entrant shell window callbacks.
        let _banners = notifications::banners::start(hinstance);
        tracing::info!(ms = startup.elapsed().as_millis() as u64, "startup: message loop ready");
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}

/// Passed as `register_class`'s `background` to request a *null* class
/// background brush (no auto-erase) instead of a solid color — not a valid
/// `COLORREF` (whose high byte is always 0), so it can't collide with a
/// real color.
const NULL_BRUSH_SENTINEL: u32 = 0xFFFF_FFFF;

/// SAFETY: `wndproc` must be a valid `WNDPROC`-compatible function
/// pointer for the lifetime of the registered class, which holds for
/// the whole process lifetime here (classes are never unregistered).
unsafe fn register_class(
    hinstance: windows::Win32::Foundation::HINSTANCE,
    class_name: windows::core::PCWSTR,
    wndproc: WNDPROC,
    background: u32,
) -> Result<()> {
    let hbr = if background == NULL_BRUSH_SENTINEL {
        windows::Win32::Graphics::Gdi::HBRUSH(std::ptr::null_mut())
    } else {
        CreateSolidBrush(COLORREF(background))
    };
    let class = WNDCLASSW {
        lpfnWndProc: wndproc,
        hInstance: hinstance,
        lpszClassName: class_name,
        hCursor: LoadCursorW(None, IDC_ARROW).map_err(Error::Windows)?,
        hbrBackground: hbr,
        ..Default::default()
    };
    if RegisterClassW(&class) == 0 {
        return Err(Error::Windows(windows::core::Error::from_win32()));
    }
    Ok(())
}

/// Enables or disables the simplest DWM blur-behind for `hwnd` — see
/// Task 13's original doc comment on `enable_blur_behind` for why this
/// isn't a Mica/acrylic material. `enabled = false` sends `fEnable =
/// false`, which is the documented way to turn blur-behind back off,
/// unlike simply not calling this function again.
fn set_blur_behind(hwnd: HWND, enabled: bool) {
    use windows::Win32::Graphics::Dwm::{DwmEnableBlurBehindWindow, DWM_BLURBEHIND, DWM_BB_ENABLE};
    let bb = DWM_BLURBEHIND {
        dwFlags: DWM_BB_ENABLE,
        fEnable: enabled.into(),
        ..Default::default()
    };
    // SAFETY: `hwnd` is caller-supplied and must be a valid window (both
    // call sites — startup and live reload — satisfy this); `bb` is a
    // local outliving this synchronous call.
    unsafe {
        let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
    }
}

/// Runs `f` on the dock window identified by `hwnd`, **detached from
/// `STATE`**: the dock is moved out of `AppState.docks` before `f` runs
/// and put back after. This is essential — `f` (a tick/click/menu) calls
/// Win32 APIs like `SetWindowPos`, `SetForegroundWindow`, and
/// `TrackPopupMenu` that *synchronously* re-enter `wndproc`, whose very
/// first line (`role_of`) borrows `STATE`. Holding `STATE`'s borrow across
/// those calls aborts the process with "already borrowed" (a non-unwinding
/// panic). With the dock detached, the re-entrant `wndproc` sees this hwnd
/// as `Role::Other` and routes those internal messages to `DefWindowProcW`,
/// which is exactly right. No-op if no dock matches `hwnd`.
fn with_dock_detached(hwnd: HWND, f: impl FnOnce(&mut desktop_dock::DockWindow)) {
    let taken = STATE.with(|s| {
        let mut borrow = s.borrow_mut();
        let st = borrow.as_mut()?;
        let idx = st.docks.iter().position(|d| d.hwnd == hwnd)?;
        Some(st.docks.swap_remove(idx))
    });
    let Some(mut dock) = taken else { return };
    f(&mut dock);
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.docks.push(dock);
        }
    });
}

/// Reconciles the persistent desktop docks with the current `dock_mode` /
/// icon-size config, after a live reload. Tears down any existing docks
/// and recreates one per monitor if a persistent mode is selected —
/// reloads only happen when the user actually changes a setting, so the
/// momentary flash is a non-issue.
fn sync_desktop_dock() {
    refresh_desktop_docks(&monitors::monitors_sorted_by_x());
}

fn refresh_desktop_docks(monitors: &[monitors::MonitorInfo]) {
    // Take the docks out of STATE *before* destroying them: `DestroyWindow`
    // synchronously re-enters `wndproc` (WM_DESTROY/WM_NCDESTROY), which
    // borrows STATE — see `with_dock_detached` for why holding the borrow
    // across that would abort the process.
    let mut old = STATE.with(|s| {
        s.borrow_mut().as_mut().map(|st| std::mem::take(&mut st.docks)).unwrap_or_default()
    });
    for dock in &mut old {
        dock.destroy();
    }
    drop(old);

    let mode = state::dock_mode();
    if mode == "overview" {
        return;
    }
    let (icon_size, _) = state::dock_config();
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else { return };
    let hinstance = windows::Win32::Foundation::HINSTANCE(module.0);
    let mut docks = Vec::new();
    for monitor in monitors {
        if let Some(dock) =
            desktop_dock::DockWindow::create(hinstance, monitor.rect, monitors::overview_dpi(monitor.dpi), icon_size, &mode)
        {
            docks.push(dock);
        }
    }
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.docks = docks;
        }
    });
}

/// Not a real Win32-defined message; app-private, matching the pattern
/// `apps/settings/src/imp/tray.rs`'s `WM_TRAYICON` uses.
const WM_APP_CONFIG_RELOADED: u32 = WM_APP + 1;
/// Settings cleared search history: forget what this process remembers.
const WM_APP_SEARCH_CLEAR_HISTORY: u32 = WM_APP + 5;
/// A wheel / two-finger-scroll event, posted from the low-level mouse
/// hook (which must only enqueue) for the UI thread to turn into gesture
/// progress. Payload packed by `gestures::pack_scroll`.
pub(crate) const WM_APP_GESTURE_SCROLL: u32 = WM_APP + 2;
/// Super plus a digit, posted from the low-level keyboard hook with the
/// dock position in `wparam`.
pub(crate) const WM_APP_DOCK_HOTKEY: u32 = WM_APP + 7;
const WM_APP_SYSTEM_SHORTCUT: u32 = WM_APP + 45;
/// A left mouse press anywhere, posted from the low-level mouse hook with
/// the screen point packed in `lparam` (see `genie::on_press`).
pub(crate) const WM_APP_PRESS: u32 = WM_APP + 8;

/// Turns three- and four-finger swipes on or off: reading the pad, and
/// taking those gestures from Windows, go together. Windows keeps its
/// own swipes unless the pad can actually be read, or the user would
/// lose them and get nothing back.
/// Starts `groveshell-cli restart-explorer` from beside this exe, with no
/// console and outside the shell's job, so it outlives the shell.
fn restart_explorer_detached() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Some(cli) = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("groveshell-cli.exe"))) else {
        return;
    };
    match std::process::Command::new(&cli)
        .arg("restart-explorer")
        .creation_flags(groveshell_common::jobobject::CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(_) => tracing::info!("shutdown: asked for an Explorer restart so the touchpad swipes apply"),
        Err(e) => tracing::warn!(error = ?e, "shutdown: could not start the Explorer restart"),
    }
}

fn apply_touchpad_gestures(target: HWND, enabled: bool) {
    if enabled && touchpad::register(target) {
        groveshell_common::touchpad_gestures::suppress();
    } else {
        touchpad::unregister();
        groveshell_common::touchpad_gestures::restore();
    }
}

/// Debug builds only: a finger swipe event posted by a test script.
/// Touchpad contacts cannot be injected (`SendInput` makes mouse events,
/// not HID reports), so without this the whole path from recognizer to
/// overview could only be exercised by hand. `wparam` is the event (0
/// begin vertical, 1 begin horizontal, 2 update, 3 end) and `lparam`
/// its travel in hundredths of a millimetre.
#[cfg(debug_assertions)]
pub(crate) const WM_APP_DEBUG_SWIPE: u32 = WM_APP + 3;

/// A capture of the desktop has arrived from its worker thread;
/// `lparam` owns it. See `desktop_capture`.
pub(crate) const WM_APP_DESKTOP_CAPTURED: u32 = WM_APP + 4;

thread_local! {
    // The calendar, unlike the primary bar, survives every monitor change.
    // GPU painting can request a capture while AppState is already borrowed.
    static CAPTURE_TARGET: std::cell::Cell<HWND> = std::cell::Cell::new(HWND::default());
}

/// Asks for a fresh picture of the desktop for the overview's cards.
pub(crate) fn request_desktop_capture() {
    let target = CAPTURE_TARGET.with(std::cell::Cell::get);
    if !target.0.is_null() {
        desktop_capture::request(target, WM_APP_DESKTOP_CAPTURED);
    }
}

/// Sent by DWM to every top-level window when the user changes their
/// Windows accent color. Not surfaced by the `windows` crate under a
/// friendly name, so it's defined here (the documented value).
const WM_DWMCOLORIZATIONCOLORCHANGED: u32 = 0x0320;

/// Invalidates every shell window (bars, overviews, and the two flyouts)
/// so a palette-affecting change — currently a live accent-color update —
/// repaints them all. Reads only HWNDs out of `STATE`, briefly.
fn invalidate_all_shell_windows() {
    let hwnds: Vec<HWND> = STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return Vec::new() };
        let mut v: Vec<HWND> = st.bars.iter().map(|b| b.hwnd).collect();
        v.extend(st.overviews.values().map(|o| o.hwnd));
        v.push(st.calendar_hwnd);
        v.push(st.quick_settings_hwnd);
        v
    });
    for hwnd in hwnds {
        // SAFETY: each hwnd is a live shell window owned by this process;
        // `InvalidateRect` on a stale handle is a harmless no-op.
        unsafe {
            let _ = InvalidateRect(hwnd, None, true);
        }
    }
}

/// Re-asserts the backdrop material, corner preference, and dark-mode tint
/// on every shell window (spec §3). Called when the theme changes, since
/// `DWMWA_USE_IMMERSIVE_DARK_MODE` is a per-window attribute that has to be
/// set again for DWM to re-tint the material.
///
/// The bar and flyouts can use Acrylic. Overviews are left
/// alone — they are full-screen surfaces that paint their own dimmed
/// backdrop and are out of this pass's scope.
fn reapply_shell_materials() {
    let (bars, flyouts): (Vec<HWND>, Vec<HWND>) = STATE.with(|s| {
        let state = s.borrow();
        let Some(st) = state.as_ref() else { return (Vec::new(), Vec::new()) };
        (
            st.bars.iter().map(|b| b.hwnd).collect(),
            vec![st.calendar_hwnd, st.quick_settings_hwnd],
        )
    });
    for hwnd in bars {
        apply_surface_material(hwnd, design::material::Surface::Bar);
    }
    for hwnd in flyouts {
        apply_surface_material(hwnd, design::material::Surface::Flyout);
    }
}

/// Our final frame already closes the surface. A second DWM transition
/// can keep a snapshot of its last visible bounds on screen.
fn disable_native_transitions(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
    let disabled = windows::Win32::Foundation::TRUE;
    // SAFETY: shell-owned HWND and a live BOOL of the indicated size.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&disabled as *const windows::Win32::Foundation::BOOL).cast(),
            std::mem::size_of_val(&disabled) as u32,
        );
    }
}

fn apply_surface_material(hwnd: HWND, surface: design::material::Surface) {
    let blur = glass::blur(surface);
    if !design::material::apply_with_blur(hwnd, surface, blur) {
        set_blur_behind(hwnd, blur);
    }
}

/// Binds the `groveshell-ui` pipe and, on each `config.reload` message,
/// reloads `config.toml` and posts `WM_APP_CONFIG_RELOADED` to the
/// primary bar's window so the actual re-apply happens on the main
/// thread. Mirrors `apps/host`'s `serve_ping` shape (bind-accept loop,
/// one thread per connection) but only ever expects this one message
/// type.
fn config_reload_listener() {
    loop {
        let conn = match groveshell_ipc::pipe::bind_and_accept("groveshell-ui") {
            Ok(conn) => conn,
            Err(e) => {
                tracing::error!(error = ?e, "failed to bind groveshell-ui pipe; retrying");
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        std::thread::spawn(move || handle_config_reload_connection(conn));
    }
}

fn handle_config_reload_connection(mut conn: std::fs::File) {
    let Ok(request) = groveshell_ipc::framing::read_envelope(&mut conn) else { return };
    let message = match request.message_type.as_str() {
        groveshell_ipc::message_type::CONFIG_RELOAD => WM_APP_CONFIG_RELOADED,
        groveshell_ipc::message_type::SEARCH_CLEAR_HISTORY => WM_APP_SEARCH_CLEAR_HISTORY,
        _ => return,
    };
    // Deliberately `state::primary_bar_hwnd()` (a plain atomic), not
    // `STATE.with(...)`: this runs on a pipe-connection thread, and
    // `STATE` is thread-local to the UI thread — reading it here would
    // silently and permanently see `None` instead of the real value. See
    // `state::PRIMARY_BAR_HWND`'s doc comment.
    if let Some(hwnd) = state::primary_bar_hwnd() {
        // SAFETY: `hwnd` is a valid, process-lifetime window; posting a
        // message across threads is the documented, safe way to hand
        // work back to a window's owning thread.
        unsafe {
            let _ = PostMessageW(hwnd, message, WPARAM(0), LPARAM(0));
        }
    }
}

fn release_primary_bar_extras(hwnd: HWND) {
    // SAFETY: the former primary bar is still live on this UI thread.
    unsafe {
        let _ = KillTimer(hwnd, CLOCK_TIMER_ID);
        let _ = KillTimer(hwnd, keyboard_layout::REFRESH);
        let _ = KillTimer(hwnd, HOTCORNER_TIMER_ID);
        for id in [HOTKEY_WS_PREV, HOTKEY_WS_NEXT, HOTKEY_MOVE_WIN_PREV, HOTKEY_MOVE_WIN_NEXT] {
            let _ = UnregisterHotKey(hwnd, id);
        }
    }
}

/// Installed at startup and after transferring ownership to another bar.
pub(crate) fn install_primary_bar_extras(hwnd: HWND) {
    keyboard_layout::refresh();
    // SAFETY: all Win32 calls here are best-effort registrations against
    // a single valid window handle the caller owns; failure (e.g.
    // another app already holds one of these hotkey combinations)
    // degrades that one feature rather than being fatal.
    unsafe {
        SetTimer(hwnd, CLOCK_TIMER_ID, 1000, None);
        let _ = RegisterHotKey(hwnd, HOTKEY_WS_PREV, MOD_CONTROL | MOD_ALT, VK_LEFT.0 as u32);
        let _ = RegisterHotKey(hwnd, HOTKEY_WS_NEXT, MOD_CONTROL | MOD_ALT, VK_RIGHT.0 as u32);
        let _ = RegisterHotKey(
            hwnd,
            HOTKEY_MOVE_WIN_PREV,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT,
            VK_LEFT.0 as u32,
        );
        let _ = RegisterHotKey(
            hwnd,
            HOTKEY_MOVE_WIN_NEXT,
            MOD_CONTROL | MOD_ALT | MOD_SHIFT,
            VK_RIGHT.0 as u32,
        );
        SetTimer(hwnd, HOTCORNER_TIMER_ID, HOTCORNER_INTERVAL_MS, None);
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let role = role_of(hwnd);
    if matches!(msg, WM_CANCELMODE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_KEYDOWN) {
        jump_list::cancel(hwnd);
    }

    match msg {
        WM_PAINT => match role {
            Role::Bar { is_primary, monitor } => {
                // A bar with a composition surface paints through
                // `bar_gpu`, which can be translucent over Acrylic; one
                // without falls back to the opaque GDI painter. The paint
                // still has to be validated either way, or Windows would
                // keep resending WM_PAINT forever.
                let has_surface = STATE.with(|s| {
                    s.borrow()
                        .as_ref()
                        .and_then(|st| st.bars.iter().find(|b| b.hwnd == hwnd))
                        .is_some_and(|b| b.gpu.is_some())
                });
                if has_surface {
                    let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                    // SAFETY: `hwnd` is the window currently handling
                    // WM_PAINT; `ps` outlives the paired calls.
                    unsafe {
                        let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                        let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
                    }
                    bar_gpu::paint(hwnd, is_primary, &monitor);
                } else {
                    paint_bar(hwnd, is_primary, &monitor);
                }
                LRESULT(0)
            }
            Role::Overview { monitor } => {
                paint_overview(hwnd, &monitor);
                LRESULT(0)
            }
            Role::Calendar => {
                // Same `render_calendar` either way; the surface decides
                // whether it lands on the translucent Direct2D backend or
                // the opaque GDI one, exactly as Quick Settings does.
                let surface = STATE.with(|s| {
                    s.borrow()
                        .as_ref()
                        .and_then(|st| st.calendar_gpu.as_ref().map(|g| g as *const gpu::GpuSurface))
                });
                match surface {
                    Some(surface) => {
                        let dpi = GetDpiForWindow(hwnd).max(96);
                        // SAFETY: the surface lives in `AppState`, which
                        // outlives this call; the raw pointer exists only
                        // so `STATE`'s borrow ends before `redraw`, which
                        // re-enters code that borrows `STATE` again.
                        let surface = unsafe { &*surface };
                        gpu::redraw(surface, |ctx| calendar::paint_calendar_gpu(ctx, dpi));
                        let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                        let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                        let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
                    }
                    None => paint_calendar(hwnd),
                }
                LRESULT(0)
            }
            Role::QuickSettings => {
                // Same `render_panel` either way; the surface decides
                // whether it lands on the translucent Direct2D backend or
                // the opaque GDI one.
                let has_surface =
                    STATE.with(|s| s.borrow().as_ref().is_some_and(|st| st.quick_settings_gpu.is_some()));
                if has_surface {
                    let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                    // SAFETY: `hwnd` is the window handling WM_PAINT; the
                    // paint must still be validated or Windows resends it.
                    unsafe {
                        let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                        let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
                    }
                    quick_settings::paint_quick_settings_gpu(hwnd);
                } else {
                    paint_quick_settings(hwnd);
                }
                LRESULT(0)
            }
            Role::Dock => {
                // The dock's content is composited independently by
                // DirectComposition (see `desktop_dock`) — just acknowledge.
                let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            Role::Other => DefWindowProcW(hwnd, msg, wparam, lparam),
        },
        // The overview paints its own backdrop into a back buffer (see
        // `paint_overview`), so the class-brush erase pass is both
        // redundant and the source of a visible background flash
        // between erase and repaint while dragging — claim it handled.
        WM_ERASEBKGND
            if matches!(role, Role::Overview { .. } | Role::Dock) || role == Role::QuickSettings =>
        {
            // The dock paints its content onto a DirectComposition surface
            // and must keep its headroom transparent — a class-brush erase
            // would fill it with an opaque box.
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            match role {
                Role::Overview { monitor } => {
                    let x = (lparam.0 & 0xFFFF) as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
                    on_overview_drag_start(&monitor, x, y);
                    LRESULT(0)
                }
                Role::QuickSettings => {
                    let x = (lparam.0 & 0xFFFF) as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
                    on_quick_settings_mouse_down(hwnd, x, y);
                    LRESULT(0)
                }
                Role::Calendar => {
                    let x = (lparam.0 & 0xFFFF) as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
                    calendar::mouse_down(hwnd, x, y);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        // A tray icon's menu opens on the button coming *up*, as it does
        // on the real taskbar. Sent on the way down, the application
        // opened its menu while the button was still held; the menu then
        // took the release for itself and would not close on Escape or a
        // click elsewhere.
        WM_RBUTTONUP if matches!(role, Role::Bar { is_primary: true, .. }) => {
            bar::on_tray_context(hwnd, lparam.0 as u16 as i16 as i32);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if let Role::Bar { is_primary: true, .. } = &role {
                return LRESULT(0);
            }
            tracing::info!(role = ?role, "wndproc: WM_RBUTTONDOWN");
            if let Role::Overview { monitor } = role {
                let x = (lparam.0 & 0xFFFF) as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
                on_overview_right_click(&monitor, x, y);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP if matches!(role, Role::Dock) => {
            // Detached: `on_right_click` runs a modal `TrackPopupMenu` loop
            // that pumps messages and re-enters `wndproc`.
            let x = (lparam.0 & 0xFFFF) as i32;
            with_dock_detached(hwnd, |dock| dock.on_right_click(x));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            match role {
                Role::Overview { monitor } => {
                    let x = lparam.0 as i16 as i32;
                    let y = (lparam.0 >> 16) as i16 as i32;
                    if wparam.0 & (MK_LBUTTON.0 as usize) != 0 {
                        on_overview_drag_move(&monitor, x, y);
                    } else {
                        on_overview_hover(&monitor, x, y);
                    }
                }
                Role::Calendar => calendar::mouse_move(
                    hwnd, lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32,
                ),
                Role::QuickSettings => {
                    let x = (lparam.0 as u16 as i16) as i32;
                    let y = ((lparam.0 >> 16) as u16 as i16) as i32;
                    on_quick_settings_mouse_move(hwnd, x, y);
                }
                Role::Bar { is_primary, monitor } => {
                    let x = (lparam.0 & 0xFFFF) as i32;
                    on_bar_hover(hwnd, x, is_primary, &monitor);
                }
                Role::Dock => {
                    // Sets fields only (no window API) so it's safe to hold
                    // STATE's borrow here — no re-entrancy.
                    let x = (lparam.0 & 0xFFFF) as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i32;
                    let tip = STATE.with(|s| {
                        let mut state = s.borrow_mut();
                        let dock = state.as_mut()?.docks.iter_mut().find(|d| d.hwnd == hwnd)?;
                        Some(dock.on_mouse_move(x, y))
                    });
                    if let Some(tip) = tip {
                        tooltips::update(hwnd, &tip);
                        use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TRACKMOUSEEVENT, TME_LEAVE};
                        let mut tracking = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE, hwndTrack: hwnd, ..Default::default() };
                        let _ = TrackMouseEvent(&mut tracking);
                    }
                }
                _ => {}
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSELEAVE => {
            if role == Role::Dock { tooltips::update(hwnd, ""); }
            if role == Role::Calendar { calendar::mouse_leave(hwnd); }
            if role == Role::QuickSettings { quick_settings::mouse_leave(hwnd); }
            if let Role::Bar { .. } = role {
                on_bar_mouse_leave(hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL if matches!(role, Role::Overview { .. }) => {
            if let Role::Overview { monitor } = &role {
                let delta = (wparam.0 >> 16) as u16 as i16 as i32;
                // Wheel coordinates are on the screen.
                let mut pt = windows::Win32::Foundation::POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                if search::on_wheel(monitor, delta) || dock::on_dash_wheel(monitor, pt.x, pt.y, delta) {
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        last_seen::WM_LAST_SEEN => {
            last_seen::on_message(lparam);
            LRESULT(0)
        }
        search::apps::WM_SEARCH_APPS => {
            search::apps_changed();
            LRESULT(0)
        }
        search::files::WM_SEARCH_FILES => {
            search::files::on_message(lparam);
            LRESULT(0)
        }
        WM_MBUTTONUP if matches!(role, Role::Dock) => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            with_dock_detached(hwnd, |dock| dock.on_middle_click(x));
            LRESULT(0)
        }
        WM_MBUTTONUP if matches!(role, Role::Overview { .. }) => {
            if let Role::Overview { monitor } = &role {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                dock::on_dash_middle_click(monitor, x, y);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL if matches!(role, Role::Dock) => {
            // Detached: moving to a window foregrounds it, which re-enters
            // `wndproc`.
            let delta = (wparam.0 >> 16) as u16 as i16 as i32;
            let mut pt = windows::Win32::Foundation::POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            with_dock_detached(hwnd, |dock| dock.on_wheel(pt.x, delta));
            LRESULT(0)
        }
        WM_MOUSEWHEEL if role == Role::Calendar => {
            notifications::scroll(
                hwnd, (wparam.0 >> 16) as i16,
                lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32,
            );
            LRESULT(0)
        }
        WM_MOUSEWHEEL if role == Role::QuickSettings => {
            quick_settings::scroll_networks(hwnd, if (wparam.0 >> 16) as u16 as i16 > 0 { -1 } else { 1 });
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if matches!(role, Role::Bar { .. }) { on_bar_mouse_leave(hwnd); }
            if role == Role::Calendar { calendar::capture_lost(hwnd); }
            if role == Role::QuickSettings { quick_settings::capture_lost(hwnd); }
            // Mouse capture moved to some other window (or none) without
            // this one seeing the matching `WM_LBUTTONUP` first — see
            // `on_overview_capture_lost`'s doc comment for why an
            // in-progress overview drag must be dropped here rather than
            // left dangling.
            if let Role::Overview { monitor } = role {
                on_overview_capture_lost(&monitor);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            // A hand cursor over a clickable bar region — the same
            // "this hovered rect is what `on_bar_hover` just set" state
            // the hover-highlight paint reads, so the two always agree.
            // SAFETY: `LoadCursorW`/`SetCursor` are plain, precondition-
            // free system calls.
            if let Role::Bar { .. } = role {
                let is_hovering_region = STATE.with(|s| {
                    s.borrow()
                        .as_ref()
                        .and_then(|st| st.hovered_bar_region)
                        .is_some_and(|(hover_hwnd, _)| hover_hwnd == hwnd)
                });
                if is_hovering_region {
                    unsafe {
                        if let Ok(cursor) = LoadCursorW(None, IDC_HAND) {
                            SetCursor(cursor);
                        }
                    }
                    return LRESULT(1);
                }
            }
            // Flyouts use a hand over clickable controls.
            // SAFETY: as above.
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT
                && ((role == Role::QuickSettings && quick_settings::wants_hand(hwnd))
                    || (role == Role::Calendar && calendar::wants_hand(hwnd)))
            {
                unsafe {
                    if let Ok(cursor) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(cursor);
                    }
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCHITTEST if matches!(role, Role::Dock) => {
            // Make the empty headroom above the dock panel (the room the
            // window reserves for magnified icons to pop into) click-
            // through, so it never steals clicks meant for the app window
            // behind it. The panel itself — where the icons actually sit —
            // stays interactive.
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut pt = windows::Win32::Foundation::POINT { x: sx, y: sy };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let panel_top = STATE.with(|s| {
                s.borrow()
                    .as_ref()
                    .and_then(|st| st.docks.iter().find(|d| d.hwnd == hwnd))
                    .map(|d| d.panel_top_local())
            });
            match panel_top {
                Some(top) if pt.y < top => {
                    LRESULT(windows::Win32::UI::WindowsAndMessaging::HTTRANSPARENT as isize)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_LBUTTONUP => {
            match role {
                Role::Bar { is_primary, monitor } => {
                    let x = (lparam.0 & 0xFFFF) as i32;
                    on_bar_click(hwnd, x, is_primary, &monitor);
                }
                Role::Overview { monitor } => {
                    let x = lparam.0 as i16 as i32;
                    let y = (lparam.0 >> 16) as i16 as i32;
                    on_overview_drag_end(&monitor, x, y);
                }
                Role::Calendar => calendar::mouse_up(
                    hwnd, lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32,
                ),
                Role::QuickSettings => {
                    on_quick_settings_mouse_up(hwnd, lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32);
                }
                Role::Dock => {
                    // Detached: `on_click` calls `SetForegroundWindow` /
                    // `ShellExecuteW`, which re-enter `wndproc`.
                    let x = (lparam.0 & 0xFFFF) as i32;
                    with_dock_detached(hwnd, |dock| dock.on_click(x));
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CHAR if role == Role::QuickSettings => {
            quick_settings::on_char(hwnd, wparam.0 as u16);
            LRESULT(0)
        }
        WM_CHAR if matches!(role, Role::Overview { .. }) => {
            if let Role::Overview { monitor } = role {
                on_overview_char(&monitor, wparam.0 as u32);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if role == Role::QuickSettings && quick_settings::on_key(hwnd, wparam.0 as u32, lparam.0) {
                return LRESULT(0);
            }
            if wparam.0 == VK_ESCAPE.0 as usize {
                match role {
                    Role::Overview { monitor } => {
                        // Escape backs out one layer: the full file list,
                        // then the query, then the overview itself.
                        if !search::on_key(&monitor, search::Key::Escape) {
                            close_overview(&monitor, None);
                        }
                    }
                    Role::Calendar => hide_calendar(true),
                    Role::QuickSettings => hide_quick_settings(true),
                    _ => {}
                }
            } else if let Role::Overview { monitor } = &role {
                if search::editor::on_key(hwnd, monitor, wparam.0 as u16) {
                    return LRESULT(0);
                }
                let searching = STATE
                    .with(|s| {
                        s.borrow()
                            .as_ref()
                            .and_then(|st| st.overviews.get(monitor.as_str()))
                            .map(|ov| ov.search.is_active())
                    })
                    .unwrap_or(false);
                if searching {
                    let key = match wparam.0 as u16 {
                        k if k == VK_UP.0 => Some(search::Key::Up),
                        k if k == VK_DOWN.0 => Some(search::Key::Down),
                        k if k == VK_PRIOR.0 => Some(search::Key::PageUp),
                        k if k == VK_NEXT.0 => Some(search::Key::PageDown),
                        _ => None,
                    };
                    if let Some(key) = key {
                        search::on_key(monitor, key);
                    }
                } else {
                    if wparam.0 == VK_LEFT.0 as usize {
                        on_overview_arrow(monitor, -1);
                    } else if wparam.0 == VK_RIGHT.0 as usize {
                        on_overview_arrow(monitor, 1);
                    }
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // LOWORD(wParam) == WA_INACTIVE means this window just lost
            // activation — e.g. the user clicked somewhere else — which
            // is this shell's cue to auto-dismiss a flyout, the same as
            // clicking away from the real taskbar's date/time or quick
            // settings panel does.
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                // This deactivation *is* the mouse-down of the click that
                // dismissed the flyout, and that click may be on the very
                // bar button that opened it — note it before closing, so
                // the release the bar dispatches on leaves the flyout
                // closed instead of re-opening it (the button is a
                // toggle; see `bar::note_popup_click_dismissed`).
                match role {
                    Role::Calendar => {
                        note_popup_click_dismissed(hwnd, BarRegion::Clock);
                        hide_calendar(false);
                    }
                    Role::QuickSettings => {
                        note_popup_click_dismissed(hwnd, BarRegion::QsPill);
                        hide_quick_settings(false);
                    }
                    _ => {}
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INPUT => {
            for event in touchpad::on_raw_input(lparam) {
                gestures::on_swipe(event);
            }
            // Raw input must still reach `DefWindowProc`, which frees it.
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_DESKTOP_CAPTURED => {
            if desktop_capture::on_captured(lparam) {
                overview::repaint_desktops();
                // Every overview has uploaded it; the copy here is tens
                // of megabytes nobody will read again.
                desktop_capture::release_pixels();
            }
            LRESULT(0)
        }
        #[cfg(debug_assertions)]
        WM_APP_DEBUG_SWIPE => {
            use touchpad::{Axis, SwipeEvent};
            let delta_mm = lparam.0 as f64 / 100.0;
            let event = match wparam.0 {
                0 => Some(SwipeEvent::Begin { axis: Axis::Vertical, delta_mm }),
                1 => Some(SwipeEvent::Begin { axis: Axis::Horizontal, delta_mm }),
                2 => Some(SwipeEvent::Update { delta_mm }),
                3 => Some(SwipeEvent::End),
                _ => None,
            };
            if let Some(event) = event {
                gestures::on_swipe(event);
            }
            LRESULT(0)
        }
        WM_APP_PRESS => {
            let point = windows::Win32::Foundation::POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            genie::on_press(point);
            LRESULT(0)
        }
        WM_APP_SYSTEM_SHORTCUT if matches!(role, Role::Bar { is_primary: true, .. }) => {
            movesize::run_system_shortcut(wparam.0);
            LRESULT(0)
        }
        WM_APP_DOCK_HOTKEY => {
            dock::run_dock_hotkey(wparam.0);
            LRESULT(0)
        }
        WM_APP_GESTURE_SCROLL => {
            let (wheel, horizontal) = gestures::unpack_scroll(wparam.0);
            let time_ms = lparam.0 as u32 as u64;
            // The monitor under the pointer, not the one this window is
            // on: the gesture belongs to the screen being touched.
            if let Some(monitor) = monitors::monitor_under_cursor() {
                gestures::on_scroll(wheel, horizontal, time_ms, &monitor);
            }
            LRESULT(0)
        }
        WM_APP_SEARCH_CLEAR_HISTORY => {
            search::clear_usage();
            LRESULT(0)
        }
        WM_APP_CONFIG_RELOADED => {
            let config_path = groveshell_common::paths::data_dir()
                .map(|d| d.join("config.toml"));
            if let Ok(path) = config_path {
                let new_config = groveshell_config::load_or_default(&path);
                tracing::info!(config = ?new_config, "config.reload: reapplying");
                state::set_animation_config(
                    new_config.appearance.animation_scale,
                    new_config.appearance.reduced_motion,
                );
                state::set_dock_config(new_config.appearance.dock_icon_size as i32, &new_config.appearance.dock_alignment);
                state::set_dock_features(&new_config.dock);
                state::set_bar_height_config(new_config.appearance.top_bar_height as i32);
                let scale_changed = monitors::set_overview_scale(&new_config.appearance);
                glass::configure(&new_config.appearance);
                state::set_compat_a11y_config(new_config.appearance.high_contrast, &new_config.compatibility.ignore);
                state::set_overview_appearance(new_config.appearance.overview_blur, &new_config.appearance.dock_mode);
                let touchpad_gestures = new_config.input.touchpad_gestures;
                let touchpad_was = STATE.with(|s| {
                    let mut state = s.borrow_mut();
                    let state = state.as_mut()?;
                    let was = state.config.input.touchpad_gestures;
                    state.config = new_config;
                    Some(was)
                });
                if touchpad_was.is_some_and(|was| was != touchpad_gestures) {
                    apply_touchpad_gestures(hwnd, touchpad_gestures);
                }
                reapply_shell_materials();
                invalidate_all_shell_windows();
                let (bars_snapshot, overviews_snapshot, new_bar_height) = STATE.with(|s| {
                    let state = s.borrow();
                    let st = state.as_ref();
                    (
                        st.map(|st| st.bars.iter().map(|b| (b.hwnd, b.rect)).collect::<Vec<_>>()).unwrap_or_default(),
                        st.map(|st| st.overviews.iter().map(|(name, o)| (name.clone(), o.hwnd)).collect::<Vec<_>>()).unwrap_or_default(),
                        st.map(|st| st.config.appearance.top_bar_height).unwrap_or(BAR_HEIGHT as u32),
                    )
                });
                for (bar_hwnd, bar_rect) in &bars_snapshot {

                    // Resize the live bar window to the new height: keep
                    // its existing x/y/width (the AppBar-assigned rect
                    // from creation, mirrored in `BarWindow::rect`), only
                    // change the height. Uses this bar's own monitor's
                    // DPI, since different monitors can be scaled
                    // differently — mirrors the creation-time
                    // `scaled(config.appearance.top_bar_height, monitor.dpi)`
                    // math in `main()`.
                    let dpi = GetDpiForWindow(*bar_hwnd).max(96);
                    let region_w = bar_rect.right - bar_rect.left;
                    let region_h = scaled(new_bar_height as i32, dpi);
                    let _ = SetWindowPos(
                        *bar_hwnd,
                        None,
                        0,
                        0,
                        region_w,
                        region_h,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );

                    // Recompute the rounded-bottom-corners region the same
                    // way the creation path does (see `main`'s bar-creation
                    // loop) — the old region was sized for the old height.
                    let radius = scaled(BAR_CORNER_RADIUS, dpi);
                    let region = CreateRoundRectRgn(0, 0, region_w + 1, region_h + 1, radius * 2, radius * 2);
                    let top_square = CreateRectRgn(0, 0, region_w + 1, (region_h - radius).max(0));
                    CombineRgn(region, region, top_square, RGN_OR);
                    let _ = DeleteObject(top_square);
                    SetWindowRgn(*bar_hwnd, region, true);

                    let _ = InvalidateRect(*bar_hwnd, None, true);
                }
                // The overview backdrop blur is rendered by us now (see the
                // note at overview-window creation), driven by the
                // `overview_blur` mirror updated above — so a live reload
                // only needs to repaint, not toggle DWM blur-behind. The
                // backdrop is painted once per window and cached, so the
                // gate has to be cleared or the toggle would not show up
                // until the overview window was recreated.
                overview::invalidate_cached_overview_paints();
                for (monitor, overview_hwnd) in &overviews_snapshot {
                    if scale_changed {
                        overview::rebuild_open_overview_pages(monitor);
                    }
                    let _ = InvalidateRect(*overview_hwnd, None, true);
                }

                // Reconcile the persistent desktop dock with the (possibly
                // changed) dock_mode / icon size.
                sync_desktop_dock();
                genie::sync_system_animation();
            }
            LRESULT(0)
        }
        WM_DWMCOLORIZATIONCOLORCHANGED => {
            // The user changed their Windows accent — re-read it and
            // repaint every shell surface so active dots, focus rings, and
            // toggles pick up the new color live (spec §4.1).
            design::color::refresh_accent();
            // The workspace strip only repaints when the page count or
            // current page changes, neither of which an accent change
            // touches — so clear that gate explicitly.
            overview::invalidate_cached_overview_paints();
            invalidate_all_shell_windows();
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // Windows broadcasts `WM_SETTINGCHANGE` with the literal
            // "ImmersiveColorSet" when the light/dark apps preference
            // changes — which is also exactly what `theme::
            // set_apps_use_light_theme` sends after the Quick Settings
            // theme chip writes the registry, so the shell restyles itself
            // live from its own toggle with no extra wiring (spec §4.1).
            //
            // Other `WM_SETTINGCHANGE` reasons (metrics, policy, locale)
            // share this message, so the string is checked before doing any
            // work; `lparam` is null for several of them.
            let is_color_change = if lparam.0 == 0 {
                false
            } else {
                // SAFETY: a non-null `lparam` on this message is a
                // null-terminated wide string owned by the sender and valid
                // for the duration of the message dispatch; the length is
                // bounded before reading so a malformed, unterminated
                // string cannot run off the end.
                unsafe {
                    let ptr = lparam.0 as *const u16;
                    let mut len = 0usize;
                    while len < 64 && *ptr.add(len) != 0 {
                        len += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
                        == "ImmersiveColorSet"
                }
            };
            if is_color_change {
                design::color::refresh_theme();
                design::color::refresh_accent();
                reapply_shell_materials();
                invalidate_all_shell_windows();
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HOTKEY_WS_PREV => switch_workspace_relative(-1),
                HOTKEY_WS_NEXT => switch_workspace_relative(1),
                HOTKEY_MOVE_WIN_PREV => move_focused_window_relative(-1),
                HOTKEY_MOVE_WIN_NEXT => move_focused_window_relative(1),
                _ => {}
            }
            LRESULT(0)
        }
        WM_DPICHANGED if matches!(role, Role::Bar { .. }) => {
            // A scale-only change need not broadcast WM_DISPLAYCHANGE.
            // Coalesce all bars on the same timer as display hotplug.
            let target = CAPTURE_TARGET.with(std::cell::Cell::get);
            if !target.0.is_null() {
                hotplug::schedule(target);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE if role == Role::Calendar => {
            movesize::cancel_display_drag();
            hotplug::schedule(hwnd);
            LRESULT(0)
        }
        WM_POWERBROADCAST if role == Role::Calendar && hotplug::is_resume(wparam.0) => {
            movesize::cancel_display_drag();
            hotplug::schedule(hwnd);
            LRESULT(1)
        }
        WM_TIMER => {
            match wparam.0 {
                jump_list::TIMER => jump_list::tick(hwnd),
                hotplug::REFRESH_TIMER if role == Role::Calendar => hotplug::refresh(hwnd),
                quick_settings::QS_TIMER_ID if role == Role::QuickSettings => quick_settings::tick(hwnd),
                calendar::CAL_TIMER_ID if role == Role::Calendar => calendar::tick(hwnd),
                notifications::TIMER if role == Role::Calendar => notifications::tick(hwnd),
                ANIM_TIMER_ID => {
                    if let Role::Overview { monitor } = role {
                        on_animation_tick(&monitor);
                    }
                }
                gestures::GESTURE_IDLE_TIMER_ID => {
                    if let Role::Overview { monitor } = role {
                        gestures::on_idle_timeout(&monitor);
                    }
                }
                SYNC_TIMER_ID => on_window_sync_timer(hwnd),
                HOTCORNER_TIMER_ID => check_hot_corners(),
                DRAG_TIMER_ID => on_drag_timer(),
                desktop_dock::DOCK_TIMER_ID if matches!(role, Role::Dock) => {
                    // Detached: `tick` calls `SetWindowPos` (autohide slide),
                    // which synchronously re-enters `wndproc`.
                    with_dock_detached(hwnd, |dock| dock.tick());
                }
                keyboard_layout::REFRESH => {
                    let _ = KillTimer(hwnd, keyboard_layout::REFRESH);
                    keyboard_layout::refresh();
                    bar::refresh_bar_indicator();
                }
                CLOCK_TIMER_ID => {
                    keyboard_layout::refresh();
                    tray_icons::refresh();
                    control_state::poll();
                    control_state::request(control_state::Action::Refresh);
                    let bars = STATE.with(|s| {
                        let state = s.borrow();
                        let Some(st) = state.as_ref() else { return Vec::new() };
                        let all = st.config.appearance.clock_and_controls_on_all_monitors;
                        st.bars.iter()
                            .filter(|b| bar::Controls::new(b.is_primary, all).status)
                            .map(|b| b.hwnd)
                            .collect::<Vec<_>>()
                    });
                    for bar in bars {
                        // Erasing the background makes the indicators flash.
                        let _ = InvalidateRect(bar, None, false);
                    }
                    // Backstop missed show events, including a secondary
                    // taskbar revealed while the primary stays hidden.
                    set_taskbar_windows_visible(false);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            jump_list::cancel(hwnd);
            if role == Role::Dock { tooltips::destroy(hwnd); }
            if let Role::Bar { is_primary, .. } = role {
                tooltips::destroy(hwnd);
                unregister_appbar(hwnd);
                if is_primary {
                    // Whatever stops the shell gives it a few seconds to
                    // exit and then kills it, so what the user would be
                    // stuck with goes first: the taskbar (auto-hide off
                    // again), their windows, and the work areas. The
                    // touchpad restore below broadcasts a settings change
                    // to every window and has measured past two seconds
                    // on its own; ahead of the taskbar, it pushed the
                    // taskbar past the kill and left auto-hide on.
                    // The hooks come off first (they cost nothing), so
                    // unparking below isn't followed as window moves.
                    let started = std::time::Instant::now();
                    uninstall_win_event_hooks();
                    uninstall_move_size_hooks();
                    set_windows_taskbar_visible(true);
                    // Without a workspace manager running, "parked
                    // off-screen" just means "stranded off-screen" —
                    // bring every tracked window back before going
                    // away. (A hard kill still strands them; the
                    // `top` guard in `park_window`/`unpark_window`
                    // lets the next run recover those.)
                    let tracked: Vec<isize> = STATE.with(|s| {
                        s.borrow()
                            .as_ref()
                            .map(|st| st.workspaces.all_tracked_windows())
                            .unwrap_or_default()
                    });
                    for tracked_hwnd in tracked {
                        unpark_window(HWND(tracked_hwnd as *mut c_void));
                    }
                    restore_work_areas();
                    genie::uninstall_hook();
                    genie::give_back_system_animation();
                    tracing::info!(ms = started.elapsed().as_millis() as u64, "shutdown: desktop given back");

                    tray_icons::shutdown();
                    release_primary_bar_extras(hwnd);
                    apply_touchpad_gestures(hwnd, false);
                    // Swipes switched back on only work once Explorer
                    // restarts. That takes a few seconds and must not be
                    // cut short by whoever is waiting for this process to
                    // exit, so a separate, detached cli does it.
                    if groveshell_common::touchpad_gestures::reload_pending() && !groveshell_common::explorer::updating() {
                        restart_explorer_detached();
                    }
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        fullscreen::RECHECK if matches!(role, Role::Bar { is_primary: true, .. }) => {
            fullscreen::update(&monitors::monitors_sorted_by_x(), true);
            LRESULT(0)
        }
        // AppBar notifications are global. Re-evaluate the actual display
        // after the shell callback instead of lowering every monitor.
        desktop_dock::APPBAR_CALLBACK_MSG if wparam.0 as u32 == windows::Win32::UI::Shell::ABN_FULLSCREENAPP => {
            fullscreen::schedule();
            LRESULT(0)
        }
        // Windows AppBar notification for a reserving "always" dock (e.g.
        // `ABN_POSCHANGED` when another AppBar appears or the resolution
        // changes) — re-commit the dock's reserved strip. Detached from
        // STATE because `on_appbar_notify` calls `SHAppBarMessage`, which
        // can re-enter `wndproc` (see `with_dock_detached`).
        m if m == desktop_dock::APPBAR_CALLBACK_MSG && matches!(role, Role::Dock) => {
            with_dock_detached(hwnd, |dock| dock.on_appbar_notify(wparam.0 as u32));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
