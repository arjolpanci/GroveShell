//! The control center: the flyout opened from the bar's status pill.
//!
//! GNOME's structure in Windows 11 materials: pill toggles that say what
//! they are connected to, the volume slider, and a footer with battery
//! and the settings / lock / power buttons. Fully custom-painted and
//! custom-hit-tested (no native child controls), same approach as the
//! Activities overview.
//!
//! The window is exactly the card. It is deliberately *not* layered:
//! `WS_EX_LAYERED` blocks the Windows 11 backdrop material, so DWM draws
//! the round corners and shadow (`design::material`) and the dropdown
//! reveal in [`apply_reveal`] only ever changes the window's height.
//!
//! Every rect and hit area comes from `qs_layout::layout`, a pure function
//! of DPI, page and what is present. The window and its surface are
//! created at the tallest the panel can be; the window's height follows
//! the current page's layout, so no page carries an empty band.

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, InvalidateRect, ScreenToClient, SelectObject, DT_END_ELLIPSIS,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, PAINTSTRUCT,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, SetForegroundWindow, ShowWindow, SW_HIDE, SW_SHOW,
};

use super::calendar::hide_calendar;
use super::canvas::Canvas;
use groveshell_ui_kit::hover;
use super::control_state::{self, Action};
use super::devices;
use super::wifi::{Network, NetworkId, Secret, Setup};
use super::icons::{volume_icon, Icon};
use super::overview::close_overview;
pub(crate) use super::qs_layout::{QS_MAX_HEIGHT, QS_WIDTH};
use super::qs_layout::{layout, rect_of, Page, PanelLayout, Presence, Target, Toggle, MAX_NETWORK_ROWS};
use super::session_menu::{needs_confirm, SessionAction};
use super::state::{scaled, STATE};
use std::cell::RefCell;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
};

pub(crate) const QS_TIMER_ID: usize = 71;

/// Wi-Fi rows can be reordered or change action during a scan.
#[derive(Debug, PartialEq, Eq)]
struct Press {
    page: Page,
    target: Target,
    device: Option<devices::Row>,
    network: Option<(NetworkId, String, bool, bool)>,
}

fn button_at(dpi: u32, x: i32, y: i32) -> Option<Press> {
    let page = INTERACTION.with(|i| i.borrow().page);
    let target = super::qs_layout::hit(&current_layout(dpi), x, y)?;
    let network = if let Target::Network(index) = target {
        let networks = visible_networks();
        let n = networks.get(index)?;
        Some((n.id.clone(), n.profile.clone(), n.connected, n.connectable))
    } else if target == Target::WifiLogin {
        let snap = control_state::snapshot();
        let n = snap.login_network()?;
        Some((n.id.clone(), n.profile.clone(), true, n.connectable))
    } else {
        None
    };
    let device = match target {
        Target::Link(index) => devices::rows(page).get(index).cloned(),
        _ => None,
    };
    Some(Press { page, target, network, device })
}

struct Interaction {
    page: Page,
    hover: Option<Target>,
    focus: Option<Target>,
    motion: super::flyout::Flyout,
    reveal_from: i32,
    network_offset: usize,
    /// The window's height easing between two pages (or as a page grows
    /// or shrinks), once the open animation has finished.
    tween: Option<HeightTween>,
    /// The slider the pointer is dragging, if any.
    drag: Option<Target>,
    press: Option<Press>,
    /// How lit each recently hovered target is, 0..1: easing up for the
    /// one under the pointer, back down for the ones it left.
    glows: Vec<(Target, f32)>,
    /// The page sliding out while the current one slides in.
    transition: Option<PageTransition>,
    /// A Power page action waiting for the second click that confirms it.
    armed: Option<SessionAction>,
}
struct PasswordEntry {
    rejected: bool,
    network: Network,
    password: Secret,
    automatic: bool,
    hint: &'static str,
}

impl PasswordEntry {
    fn edit(&mut self, unit: u16) {
        if self.rejected {
            if unit == 8 {
                self.rejected = false;
                self.hint = "Enter 8–63 characters.";
            }
            return;
        }
        if unit > 126 || (self.password.len() == 63 && unit != 8) {
            self.rejected = true;
            self.hint = "Use Backspace to undo or try All networks.";
            return;
        }
        self.password.edit(unit);
        self.hint = "Enter 8–63 characters.";
    }

    fn new(network: Network) -> Self {
        Self {
            rejected: false,
            network,
            password: Secret::default(),
            automatic: false,
            hint: "Enter 8–63 characters.",
        }
    }
}

thread_local! {
    static PASSWORD: RefCell<Option<PasswordEntry>> = const { RefCell::new(None) };
    static INTERACTION: RefCell<Interaction> = RefCell::new(Interaction {
        page: Page::Home, hover: None, focus: None, motion: super::flyout::Flyout::new(), reveal_from: 0, network_offset: 0, tween: None,
        drag: None, press: None, glows: Vec::new(), transition: None, armed: None,
    });
    static BRIGHTNESS: std::cell::Cell<BrightnessSend> = const { std::cell::Cell::new(BrightnessSend { in_flight: None, wanted: None, last_sent: None }) };
}

/// Brightness changes are slow (a WMI call each) and a drag produces
/// dozens a second, so at most one is in flight; whatever the pointer
/// wanted most recently goes next.
#[derive(Clone, Copy)]
struct BrightnessSend {
    in_flight: Option<u8>,
    wanted: Option<u8>,
    last_sent: Option<u8>,
}

/// The value to send now, if any: the latest wanted one, once nothing is
/// in flight and it differs from what was last sent.
fn next_send(in_flight: Option<u8>, wanted: Option<u8>, last_sent: Option<u8>) -> Option<u8> {
    if in_flight.is_some() || wanted == last_sent {
        return None;
    }
    wanted
}

fn pump_brightness() {
    let mut b = BRIGHTNESS.with(|c| c.get());
    if let Some(value) = next_send(b.in_flight, b.wanted, b.last_sent) {
        if control_state::request(Action::Brightness(value)) {
            b.in_flight = Some(value);
            b.last_sent = Some(value);
        }
    }
    BRIGHTNESS.with(|c| c.set(b));
}

fn want_brightness(percent: u8) {
    BRIGHTNESS.with(|c| {
        let mut b = c.get();
        b.wanted = Some(percent.min(100));
        c.set(b);
    });
    pump_brightness();
}

/// The worker answered; whatever was in flight has landed (or failed,
/// in which case the next snapshot shows the real value).
fn brightness_landed() {
    BRIGHTNESS.with(|c| {
        let mut b = c.get();
        b.in_flight = None;
        c.set(b);
    });
    pump_brightness();
}

/// What the brightness slider shows: the value under the pointer while a
/// drag is still being applied, otherwise what Windows reports.
fn shown_brightness(snapshot: &control_state::Snapshot) -> u8 {
    let b = BRIGHTNESS.with(|c| c.get());
    let dragging = INTERACTION.with(|i| i.borrow().drag == Some(Target::Brightness));
    if dragging || b.in_flight.is_some() {
        if let Some(w) = b.wanted {
            return w;
        }
    }
    snapshot.brightness.unwrap_or(0)
}

/// One page giving way to another: the old one slides out and fades
/// while the new one slides in from the other side, over the same time
/// the window's height eases between them.
#[derive(Clone, Copy)]
struct PageTransition {
    from: Page,
    /// Deeper into a detail page (content moves left), rather than back
    /// out to Home (content moves right).
    forward: bool,
    started: std::time::Instant,
}

/// How far along `tr` is, 0..1, on the height tween's clock.
fn page_progress(tr: PageTransition) -> f32 {
    let duration = super::design::motion::effective_ms(super::design::motion::FAST_MS);
    if duration == 0 {
        return 1.0;
    }
    (tr.started.elapsed().as_millis() as f32 / duration as f32).min(1.0)
}

/// How far pages slide during a transition (96 DPI).
const PAGE_SLIDE: i32 = 36;
/// How lit `target` is right now, eased, 0..1.
fn glow(target: Target) -> f32 {
    INTERACTION.with(|i| hover::ease(&i.borrow().glows, target))
}

#[derive(Clone, Copy)]
struct HeightTween {
    from: i32,
    to: i32,
    started: std::time::Instant,
}

/// The height `t` of the way from `from` to `to`, eased like the open
/// animation. `t` past either end clamps.
fn tween_height(from: i32, to: i32, t: f32) -> i32 {
    let p = super::design::motion::ease_out_cubic(t.clamp(0.0, 1.0));
    from + ((to - from) as f32 * p).round() as i32
}

/// How tall the window should end up for `page` given `snapshot`. The
/// open animation and any height tween both aim here, so a page change
/// mid-animation lands on the new page's height.
fn next_target_height(dpi: u32, page: Page, snapshot: &control_state::Snapshot) -> i32 {
    layout(dpi, page, presence(page, snapshot)).height
}

/// Eases the window from its current height to the current page's.
/// While the open animation is still running it already aims at the
/// current page, so nothing extra is needed.
fn retarget_height(hwnd: HWND) {
    // SAFETY: plain queries on a live window.
    let (dpi, from) = unsafe {
        let mut client = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
        (GetDpiForWindow(hwnd).max(96), client.bottom)
    };
    let page = INTERACTION.with(|i| i.borrow().page);
    let to = next_target_height(dpi, page, &control_state::snapshot());
    let start = INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        if i.motion.is_animating() || from == to {
            return false;
        }
        i.tween = Some(HeightTween { from, to, started: std::time::Instant::now() });
        true
    });
    if start {
        // SAFETY: `hwnd` is a live window; the timer drives `tick`.
        unsafe {
            SetTimer(hwnd, QS_TIMER_ID, super::design::motion::FRAME_INTERVAL_MS, None);
        }
    }
}

const QS_CARD_RADIUS: i32 = 8;
const QS_ICON_SIZE: i32 = 20;

/// Below this battery percentage the footer's glyph and text turn a
/// warning red rather than the normal foreground color.
const QS_LOW_BATTERY_PERCENT: u8 = 20;
/// Segoe Fluent's padlock, marking a secured network.
const QS_LOCK_GLYPH: &str = "\u{E72E}";
const SETTINGS_GLYPH: &str = "\u{E713}";
const LOCK_GLYPH: &str = "\u{E72E}";
const POWER_GLYPH: &str = "\u{E7E8}";
const BRIGHTNESS_GLYPH: &str = "\u{E706}";
const MUSIC_GLYPH: &str = "\u{E8D6}";
const PREV_GLYPH: &str = "\u{E892}";
const PLAY_GLYPH: &str = "\u{E768}";
const PAUSE_GLYPH: &str = "\u{E769}";
const NEXT_GLYPH: &str = "\u{E893}";

#[derive(Clone, Copy)]
pub(crate) struct BatteryDetail {
    pub percent: u8,
    pub charging: bool,
    // At full charge Windows clears the charging flag even on AC.
    pub plugged_in: bool,
    /// Windows' own estimate; `None` while it is still working one out,
    /// and always while charging.
    pub seconds_left: Option<u32>,
}

pub(crate) fn battery_detail() -> Option<BatteryDetail> {
    // SAFETY: `status` is a local, zeroed `SYSTEM_POWER_STATUS` that
    // outlives this synchronous call.
    unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        GetSystemPowerStatus(&mut status).ok()?;
        (status.BatteryLifePercent != 255).then_some(BatteryDetail {
            percent: status.BatteryLifePercent,
            charging: status.BatteryFlag != 255 && status.BatteryFlag & 0x08 != 0,
            plugged_in: status.ACLineStatus == 1,
            seconds_left: (status.BatteryLifeTime != u32::MAX).then_some(status.BatteryLifeTime),
        })
    }
}

/// The footer's battery text, worded the way Windows words it.
fn battery_line(detail: Option<&BatteryDetail>) -> String {
    let Some(d) = detail else {
        return "On AC power".into();
    };
    let pct = d.percent;
    if d.charging {
        return format!("{pct}% · Charging");
    }
    if pct <= QS_LOW_BATTERY_PERCENT {
        return format!("{pct}% · Low battery");
    }
    match d.seconds_left {
        Some(secs) => {
            let (h, m) = (secs / 3600, secs % 3600 / 60);
            match (h, m) {
                (0, m) => format!("{pct}% · {m} min left"),
                (h, 0) => format!("{pct}% · {h} h left"),
                (h, m) => format!("{pct}% · {h} h {m} min left"),
            }
        }
        None => format!("{pct}%"),
    }
}

/// Whether a toggle is on; `None` when the thing it controls is missing.
fn toggle_state(toggle: Toggle, s: &control_state::Snapshot) -> Option<bool> {
    match toggle {
        Toggle::Wifi => s.wifi,
        Toggle::Bluetooth => s.bluetooth,
        // "Dark style" is on when apps are *not* using the light theme.
        Toggle::Theme => s.light.map(|light| !light),
        Toggle::Airplane => s.airplane,
    }
}

fn toggle_label(toggle: Toggle) -> &'static str {
    match toggle {
        Toggle::Wifi => "Wi-Fi",
        Toggle::Bluetooth => "Bluetooth",
        Toggle::Theme => "Dark style",
        Toggle::Airplane => "Airplane mode",
    }
}

/// The second line of a toggle: what it is connected to, or its state.
fn toggle_status(toggle: Toggle, s: &control_state::Snapshot) -> String {
    if toggle == Toggle::Wifi {
        return match s.wifi {
            None => "No adapter".into(),
            Some(false) => "Off".into(),
            Some(true) => s
                .networks
                .iter()
                .find(|n| n.connected)
                .map(|n| if n.name.is_empty() { "Hidden network".to_string() } else { n.name.clone() })
                .unwrap_or_else(|| "Not connected".into()),
        };
    }
    match toggle_state(toggle, s) {
        Some(true) => "On".into(),
        Some(false) => "Off".into(),
        None => "Unavailable".into(),
    }
}

fn page_for(toggle: Toggle) -> Page {
    match toggle {
        Toggle::Wifi => Page::Wifi,
        Toggle::Bluetooth => Page::Bluetooth,
        Toggle::Theme => Page::Theme,
        Toggle::Airplane => Page::Airplane,
    }
}

/// What `page` has to make room for right now.
fn presence(page: Page, s: &control_state::Snapshot) -> Presence {
    Presence {
        brightness: s.brightness.is_some(),
        media: super::media::snapshot().is_some(),
        // The Wi-Fi page shows messages in its own summary line.
        message: page != Page::Wifi && !s.message.is_empty(),
        summary: page == Page::Wifi && !wifi_summary(s).is_empty(),
        link_count: if page == Page::Power { POWER_ROWS.len() } else { detail_links(page).len() + devices::rows(page).len() },
        network_count: s.networks.len(),
        wifi_password: page == Page::Wifi && PASSWORD.with(|p| p.borrow().is_some()),
        wifi_connected: s.login_network().is_some(),
    }
}

fn current_layout(dpi: u32) -> PanelLayout {
    let page = INTERACTION.with(|i| i.borrow().page);
    layout(dpi, page, presence(page, &control_state::snapshot()))
}

/// Paints the panel through the Direct2D backend, onto the window's
/// composition surface.
///
/// Same `render_panel` as the GDI path — only the `Canvas` differs. The
/// surface is cleared to alpha 0 first so the DWM Acrylic behind the
/// window shows through wherever the card does not paint, and the card
/// itself is drawn with the shared glass theme.
pub(crate) fn paint_quick_settings_gpu(hwnd: HWND) {
    // SAFETY: plain query on a live window.
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    let surface = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.quick_settings_gpu.as_ref().map(|g| g as *const super::gpu::GpuSurface))
    });
    let Some(surface) = surface else { return };
    // SAFETY: the surface lives in `AppState`, which outlives this call;
    // the raw pointer exists only so `STATE`'s borrow ends before
    // `redraw`, which re-enters code that borrows `STATE` again.
    let surface = unsafe { &*surface };
    super::gpu::redraw(surface, |ctx| {
        super::gpu::clear_transparent(ctx);
        render_panel(&mut super::canvas::D2DCanvas::new(ctx, dpi), dpi);
    });
}

/// Paints the panel through the GDI backend.
///
/// Only reached when the window has no composition surface; with one,
/// `paint_quick_settings_gpu` renders the same `render_panel` through the
/// Direct2D backend instead, which is the translucent path.
pub(crate) fn paint_quick_settings(hwnd: HWND) {
    // SAFETY: `hwnd` is the window currently processing `WM_PAINT`.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let target = BeginPaint(hwnd, &mut ps);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut client = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
        use windows::Win32::Graphics::Gdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, SRCCOPY,
        };
        let buffer = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, client.right, client.bottom);
        if buffer.0.is_null() || bitmap.0.is_null() {
            render_panel(&mut super::canvas::GdiCanvas::new(target, dpi), dpi);
        } else {
            let old = SelectObject(buffer, bitmap);
            render_panel(&mut super::canvas::GdiCanvas::new(buffer, dpi), dpi);
            let _ = BitBlt(target, 0, 0, client.right, client.bottom, buffer, 0, 0, SRCCOPY);
            SelectObject(buffer, old);
        }
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(buffer);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// A `size` square centred in `r`.
fn centered(r: RECT, size: i32) -> RECT {
    let cx = (r.left + r.right) / 2;
    let cy = (r.top + r.bottom) / 2;
    RECT { left: cx - size / 2, top: cy - size / 2, right: cx - size / 2 + size, bottom: cy - size / 2 + size }
}

fn union(a: RECT, b: RECT) -> RECT {
    RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) }
}

fn render_panel(c: &mut dyn Canvas, dpi: u32) {
    let (page, transition) = INTERACTION.with(|i| {
        let i = i.borrow();
        (i.page, i.transition)
    });
    let snapshot = control_state::snapshot();
    let l = layout(dpi, page, presence(page, &snapshot));
    // Without real alpha the two pages would land on each other as
    // opaque blocks, so the GDI backend just shows the new one.
    let leaving = transition
        .filter(|_| c.supports_alpha())
        .map(|tr| (tr, layout(dpi, tr.from, presence(tr.from, &snapshot))));

    // The window *is* the card; DWM draws its shadow and corners. Sheer on
    // the Direct2D backend so the Acrylic shows through; the GDI backend
    // ignores the alpha and fills opaque. Mid-transition it covers both
    // pages; the window, easing between their heights, clips the rest.
    let card = leaving.as_ref().map_or(l.card, |(_, old)| union(l.card, old.card));
    super::glass::paint(c, card, scaled(QS_CARD_RADIUS, dpi), super::glass::Panel::ControlCenter);
    c.set_font_size(super::design::typography::BODY_PX * 7 / 6);

    match leaving {
        Some((tr, old)) => {
            let t = super::design::motion::ease_out_cubic(page_progress(tr));
            let slide = scaled(PAGE_SLIDE, dpi) as f32;
            let dir = if tr.forward { 1.0 } else { -1.0 };
            c.push_layer(1.0 - t, (-dir * slide * t).round() as i32);
            paint_page(c, dpi, &old, tr.from, &snapshot);
            c.pop_layer();
            c.push_layer(t, (dir * slide * (1.0 - t)).round() as i32);
            paint_page(c, dpi, &l, page, &snapshot);
            c.pop_layer();
        }
        None => paint_page(c, dpi, &l, page, &snapshot),
    }
    draw_focus(c, dpi, &l);
}

fn paint_page(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout, page: Page, snapshot: &control_state::Snapshot) {
    if page == Page::Home {
        paint_home(c, dpi, l, snapshot);
    } else {
        paint_details(c, dpi, l, page, snapshot);
    }
    if let Some(r) = l.message.filter(|_| page != Page::Wifi) {
        c.set_text_color(COLORREF(super::design::color::text_muted()));
        c.text(r, &snapshot.message, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
}


// Draw the battery body around the text row's midpoint. Font icon
// bearings vary by Windows build and can put the glyph below the label.
fn battery_footer_rects(row: RECT, dpi: u32) -> (RECT, RECT) {
    let s = |n| scaled(n, dpi);
    let height = s(12);
    let top = row.top + (row.bottom - row.top - height) / 2;
    let icon = RECT { left: row.left, right: row.left + s(23), top, bottom: top + height };
    let label = RECT { left: icon.right + s(8), ..row };
    (icon, label)
}

fn paint_footer_battery(c: &mut dyn Canvas, icon: RECT, dpi: u32, detail: Option<&BatteryDetail>, color: COLORREF) {
    let s = |n| scaled(n, dpi);
    let mid = (icon.top + icon.bottom) / 2;
    let body = RECT { right: icon.right - s(3), ..icon };
    c.fill_round_rect(RECT { left: body.right + s(1), top: mid - s(2), right: icon.right, bottom: mid + s(2) }, s(1), color);
    c.stroke_round_rect(body, s(3), color, s(1) as f32);
    let left = body.left + s(2);
    let pct = detail.map_or(100, |d| i32::from(d.percent.min(100)));
    let width = ((body.right - left - s(2)) * pct + 50) / 100;
    if width > 0 {
        c.fill_round_rect(RECT { left, top: body.top + s(2), right: left + width, bottom: body.bottom - s(2) }, s(1), color);
    }
}

fn paint_home(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout, snapshot: &control_state::Snapshot) {
    let s = |v: i32| scaled(v, dpi);
    let text = COLORREF(super::design::color::text());
    let muted = COLORREF(super::design::color::text_muted());

    for toggle in [Toggle::Wifi, Toggle::Bluetooth, Toggle::Theme, Toggle::Airplane] {
        let (Some(body), Some(more)) = (rect_of(l, Target::Toggle(toggle)), rect_of(l, Target::ToggleMore(toggle))) else {
            continue;
        };
        let pill = union(body, more);
        let state = toggle_state(toggle, snapshot);
        let on = state == Some(true);
        let fg = chip_foreground(on, state.is_some());
        let radius = (pill.bottom - pill.top) / 2;
        let fill = if on { super::design::color::accent() } else { super::design::color::surface_overlay() };
        // The whole pill rises; only the half under the pointer lights,
        // so it is clear which of the two a click will hit.
        let (body_glow, more_glow) = (glow(Target::Toggle(toggle)), glow(Target::ToggleMore(toggle)));
        hover::raised(c, dpi, pill, radius, fill, body_glow.max(more_glow));
        for (half, level) in [(body, body_glow), (more, more_glow)] {
            if level > 0.0 {
                c.push_clip(half);
                hover::wash(c, pill, radius, fill, level);
                c.pop_clip();
            }
        }

        let icon_size = s(QS_ICON_SIZE);
        let mid = (body.top + body.bottom) / 2;
        let icon_rect = RECT { left: body.left + s(14), top: mid - icon_size / 2, right: body.left + s(14) + icon_size, bottom: mid - icon_size / 2 + icon_size };
        let icon = match (toggle, on) {
            (Toggle::Wifi, true) => Icon::Wifi,
            (Toggle::Wifi, false) => Icon::WifiOff,
            (Toggle::Bluetooth, true) => Icon::Bluetooth,
            (Toggle::Bluetooth, false) => Icon::BluetoothOff,
            (Toggle::Theme, _) => Icon::Moon,
            (Toggle::Airplane, _) => Icon::Plane,
        };
        c.icon_colored(icon_rect, icon, fg);

        let text_left = icon_rect.right + s(10);
        let text_right = body.right - s(4);
        c.set_font_size(super::design::typography::BODY_PX);
        c.set_text_color(fg);
        c.text(
            RECT { left: text_left, top: mid - s(19), right: text_right, bottom: mid },
            toggle_label(toggle),
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
        c.set_font_size(super::design::typography::BODY_PX - 2);
        c.set_text_color(if state.is_none() || on { fg } else { muted });
        c.text(
            RECT { left: text_left, top: mid, right: text_right, bottom: mid + s(19) },
            &toggle_status(toggle, snapshot),
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        c.set_font_size(super::design::typography::BODY_PX * 7 / 6);

        // The arrow is its own target: a hairline divides it from the
        // toggle, as Windows' split buttons do.
        c.fill_rect(
            RECT { left: more.left, top: more.top + s(16), right: more.left + 1, bottom: more.bottom - s(16) },
            if on { fg } else { COLORREF(super::design::color::stroke()) },
        );
        c.set_text_color(fg);
        c.glyph(centered(more, s(12)), super::glyph::CHEVRON_RIGHT);
    }

    if let Some(r) = rect_of(l, Target::Brightness) {
        // The sun sits where the speaker sits on the row below.
        let icon = RECT { left: l.card.left + s(16), right: l.card.left + s(16) + s(36), ..r };
        c.set_text_color(text);
        c.glyph(centered(icon, s(18)), BRIGHTNESS_GLYPH);
        draw_slider(c, dpi, r, shown_brightness(snapshot) as u32, glow(Target::Brightness));
    }
    if let Some(r) = rect_of(l, Target::Mute) {
        let muted_now = get_mute().unwrap_or(false);
        let halo = centered(r, s(32));
        hover::wash(c, halo, s(16), super::design::color::surface_raised(), glow(Target::Mute));
        c.icon_colored(centered(r, s(QS_ICON_SIZE)), volume_icon(muted_now, get_volume_percent().unwrap_or(0)), text);
    }
    if let Some(r) = rect_of(l, Target::Volume) {
        draw_slider(c, dpi, r, get_volume_percent().unwrap_or(0), glow(Target::Volume));
    }
    if let Some(r) = rect_of(l, Target::SoundMore) {
        let fill = super::design::color::surface_overlay();
        let lift = glow(Target::SoundMore);
        hover::raised(c, dpi, r, s(6), fill, lift);
        hover::wash(c, r, s(6), fill, lift);
        c.set_text_color(text);
        c.glyph(centered(r, s(12)), super::glyph::CHEVRON_RIGHT);
    }

    if let (Some(card), Some(info)) = (l.media, super::media::snapshot()) {
        paint_media(c, dpi, l, card, &info);
    }

    if let Some(d) = l.divider {
        c.fill_rect(d, COLORREF(super::design::color::stroke()));
    }
    if let Some(r) = l.battery {
        hover::wash(c, r, s(6), super::design::color::surface_raised(), glow(Target::Battery));
        let detail = battery_detail();
        let low = detail.as_ref().is_some_and(|d| !d.charging && d.percent <= QS_LOW_BATTERY_PERCENT);
        let color = if low { COLORREF(0x004040FF) } else if detail.is_none() { muted } else { text };
        let (icon, label) = battery_footer_rects(r, dpi);
        paint_footer_battery(c, icon, dpi, detail.as_ref(), color);
        c.set_text_color(color);
        // Media and slider labels change the current canvas font.
        c.set_font_size(super::design::typography::BODY_PX);
        c.text(
            label,
            &battery_line(detail.as_ref()),
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }
    for (target, glyph) in [(Target::Settings, SETTINGS_GLYPH), (Target::Lock, LOCK_GLYPH), (Target::Power, POWER_GLYPH)] {
        if let Some(r) = rect_of(l, target) {
            let (radius, fill, lift) = ((r.bottom - r.top) / 2, super::design::color::surface_overlay(), glow(target));
            hover::raised(c, dpi, r, radius, fill, lift);
            hover::wash(c, r, radius, fill, lift);
            c.set_text_color(text);
            c.glyph(centered(r, s(16)), glyph);
        }
    }
}

/// "Artist · App", or just the app when the track has no artist.
fn media_subtitle(info: &super::media::MediaInfo) -> String {
    if info.artist.is_empty() {
        info.app.clone()
    } else {
        format!("{} · {}", info.artist, info.app)
    }
}

fn paint_media(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout, card: RECT, info: &super::media::MediaInfo) {
    let s = |v: i32| scaled(v, dpi);
    let text = COLORREF(super::design::color::text());
    let muted = COLORREF(super::design::color::text_muted());
    let fill = super::design::color::surface_overlay();
    let open_glow = glow(Target::MediaOpen);
    hover::raised(c, dpi, card, s(8), fill, open_glow);

    let Some(open) = rect_of(l, Target::MediaOpen) else { return };
    // Opening the player is the card's left part; that part lights.
    if open_glow > 0.0 {
        c.push_clip(open);
        hover::wash(c, card, s(8), fill, open_glow);
        c.pop_clip();
    }
    let mid = (open.top + open.bottom) / 2;
    let art_size = s(44);
    let art = RECT { left: open.left + s(10), top: mid - art_size / 2, right: open.left + s(10) + art_size, bottom: mid - art_size / 2 + art_size };
    match &info.art {
        Some((pixels, w, h)) => c.bitmap_bgra(art, s(6), pixels, *w, *h),
        None => {
            c.fill_round_rect(art, s(6), COLORREF(super::design::color::accent()));
            c.set_text_color(COLORREF(super::design::color::accent_text()));
            c.glyph(centered(art, s(20)), MUSIC_GLYPH);
        }
    }

    let text_left = art.right + s(12);
    let text_right = open.right - s(4);
    c.set_text_color(text);
    c.text(
        RECT { left: text_left, top: mid - s(20), right: text_right, bottom: mid },
        if info.title.is_empty() { "Playing" } else { &info.title },
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    c.set_font_size(super::design::typography::BODY_PX - 2);
    c.set_text_color(muted);
    c.text(
        RECT { left: text_left, top: mid, right: text_right, bottom: mid + s(20) },
        &media_subtitle(info),
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    c.set_font_size(super::design::typography::BODY_PX * 7 / 6);

    let play = if info.playing { PAUSE_GLYPH } else { PLAY_GLYPH };
    for (target, glyph, enabled, size) in [
        (Target::MediaPrev, PREV_GLYPH, info.can_prev, 14),
        (Target::MediaPlayPause, play, true, 18),
        (Target::MediaNext, NEXT_GLYPH, info.can_next, 14),
    ] {
        if let Some(r) = rect_of(l, target) {
            if enabled {
                hover::wash(c, r, (r.bottom - r.top) / 2, fill, glow(target));
            }
            c.set_text_color(if enabled { text } else { muted });
            c.glyph(centered(r, s(size)), glyph);
        }
    }
}

/// The horizontal run of a slider's track inside its row: inset by the
/// thumb's radius so the thumb never pokes out of the row at 0 or 100.
fn slider_track(row: RECT, dpi: u32) -> (i32, i32) {
    (row.left + scaled(10, dpi), row.right - scaled(56, dpi))
}

/// Windows 11's slider: a thin track, the filled part in the accent, and
/// an accent dot inside a ring of the card's colour.
/// The thumb swells a little as `lift` (the hover glow) rises.
fn draw_slider(c: &mut dyn Canvas, dpi: u32, row: RECT, percent: u32, lift: f32) {
    let s = |v: i32| scaled(v, dpi);
    let (left, right) = slider_track(row, dpi);
    let mid = (row.top + row.bottom) / 2;
    c.set_font_size(12);
    c.set_text_color(COLORREF(super::design::color::text()));
    c.text(RECT { left: right + s(12), ..row }, &format!("{}%", percent.min(100)),
        DT_SINGLELINE | DT_VCENTER | windows::Win32::Graphics::Gdi::DT_RIGHT);
    let h = s(4);
    let track = RECT { left, top: mid - h / 2, right, bottom: mid - h / 2 + h };
    c.fill_round_rect(track, h / 2, COLORREF(super::design::color::surface_overlay()));
    let x = left + ((right - left) as f64 * percent.min(100) as f64 / 100.0).round() as i32;
    if x > left {
        c.fill_round_rect(RECT { right: x.max(left + h), ..track }, h / 2, COLORREF(super::design::color::accent()));
    }
    let swell = (s(2) as f32 * lift).round() as i32;
    let ring = s(20) + swell;
    let dot = s(12) + swell;
    c.fill_ellipse(
        RECT { left: x - ring / 2, top: mid - ring / 2, right: x - ring / 2 + ring, bottom: mid - ring / 2 + ring },
        COLORREF(super::design::color::surface_raised()),
    );
    c.fill_ellipse(
        RECT { left: x - dot / 2, top: mid - dot / 2, right: x - dot / 2 + dot, bottom: mid - dot / 2 + dot },
        COLORREF(super::design::color::accent()),
    );
}

/// Acquires the default audio endpoint's volume control fresh for each
/// call rather than caching it — simpler and more robust against the
/// default device changing than holding a long-lived COM object, at
/// the cost of a little overhead per volume interaction (negligible;
/// this only ever runs in response to a user opening/dragging the
/// panel).
fn with_volume<R>(f: impl FnOnce(&IAudioEndpointVolume) -> windows::core::Result<R>) -> Option<R> {
    // SAFETY: `CoInitializeEx` was called once at process startup on
    // this same thread; every call here is synchronous and its result
    // fully consumed before returning.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        f(&volume).ok()
    }
}

/// The Segoe Fluent bar glyph for a signal strength percentage.
///
/// Windows shows bars, not a number: "97%" is a diagnostic, and reading
/// it costs more attention than glancing at four bars. Four buckets,
/// clamped, so anything out of range still resolves to a real glyph.
fn signal_glyph(percent: u8) -> &'static str {
    match percent {
        0..=24 => "\u{E904}",
        25..=49 => "\u{E905}",
        50..=74 => "\u{E906}",
        _ => "\u{E907}",
    }
}

fn chip_foreground(on: bool, available: bool) -> COLORREF {
    COLORREF(if !available {
        super::design::color::text_muted()
    } else if on {
        super::design::color::accent_text()
    } else {
        super::design::color::text()
    })
}

fn detail_links(page: Page) -> Vec<(&'static str, &'static str)> {
    match page {
        Page::Wifi | Page::Home | Page::Power => vec![],
        Page::Bluetooth => vec![
            ("Bluetooth settings", "ms-settings:bluetooth"),
            ("Manage connected devices", "ms-settings:connecteddevices"),
        ],
        Page::Theme => vec![
            ("Colors and light / dark mode", "ms-settings:personalization-colors"),
            ("Choose a theme", "ms-settings:themes"),
            ("Desktop background", "ms-settings:personalization-background"),
        ],
        Page::Airplane => vec![
            ("Windows airplane mode", "ms-settings:network-airplanemode"),
            ("Wi-Fi settings", "ms-settings:network-wifi"),
            ("Bluetooth settings", "ms-settings:bluetooth"),
        ],
        Page::Battery => vec![("Power and battery settings", "ms-settings:powersleep")],
        Page::Sound => vec![
            ("Sound settings", "ms-settings:sound"),
            ("Volume mixer and app routing", "ms-settings:apps-volume"),
        ],
    }
}

fn page_title(page: Page) -> &'static str {
    match page {
        Page::Wifi => "Wi-Fi",
        Page::Bluetooth => "Bluetooth",
        Page::Theme => "Appearance",
        Page::Airplane => "Radios",
        Page::Sound => "Sound output",
        Page::Power => "Power",
        Page::Battery => "Power and battery",
        Page::Home => "",
    }
}

/// The Power page's rows: label, Segoe Fluent glyph, and what it runs.
/// Lock is not here; it has its own button in Home's footer.
const POWER_ROWS: [(&str, &str, SessionAction); 4] = [
    ("Sleep", "\u{E708}", SessionAction::Sleep),
    ("Restart", "\u{E777}", SessionAction::Restart),
    ("Shut down", "\u{E7E8}", SessionAction::ShutDown),
    ("Sign out", "\u{F3B1}", SessionAction::SignOut),
];

/// What an armed Power row says while it waits for its second click.
fn armed_label(action: SessionAction) -> &'static str {
    match action {
        SessionAction::Restart => "Click again to restart",
        SessionAction::ShutDown => "Click again to shut down",
        SessionAction::SignOut => "Click again to sign out",
        SessionAction::Sleep | SessionAction::Lock => "",
    }
}

fn paint_power(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout) {
    let s = |v: i32| scaled(v, dpi);
    let armed = INTERACTION.with(|i| i.borrow().armed);
    for (index, (label, glyph, action)) in POWER_ROWS.into_iter().enumerate() {
        let Some(rect) = rect_of(l, Target::Link(index)) else { continue };
        // An armed row turns accent, so the second click is a deliberate
        // one onto something that plainly changed.
        let fg = if armed == Some(action) {
            c.fill_round_rect(rect, s(4), COLORREF(super::design::color::accent()));
            COLORREF(super::design::color::accent_text())
        } else {
            row_background(c, dpi, Target::Link(index), rect);
            COLORREF(super::design::color::text())
        };
        let mid = (rect.top + rect.bottom) / 2;
        let glyph_box = s(16);
        c.set_text_color(fg);
        c.glyph(
            RECT { left: rect.left + s(12), top: mid - glyph_box / 2, right: rect.left + s(12) + glyph_box, bottom: mid - glyph_box / 2 + glyph_box },
            glyph,
        );
        c.text(
            RECT { left: rect.left + s(12) + glyph_box + s(12), right: rect.right - s(12), ..rect },
            if armed == Some(action) { armed_label(action) } else { label },
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }
}

fn paint_details(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout, page: Page, snapshot: &control_state::Snapshot) {
    let s = |v: i32| scaled(v, dpi);
    let text = COLORREF(super::design::color::text());
    if let Some(back) = rect_of(l, Target::Back) {
        hover::wash(c, back, s(6), super::design::color::surface_raised(), glow(Target::Back));
        c.set_text_color(text);
        c.glyph(centered(back, s(16)), super::glyph::CHEVRON_LEFT);
        c.text(
            RECT { left: back.right + s(4), top: back.top, right: l.card.right - s(16), bottom: back.bottom },
            page_title(page),
            DT_SINGLELINE | DT_VCENTER,
        );
    }
    if page == Page::Wifi {
        paint_networks(c, dpi, l, snapshot);
        return;
    }
    if page == Page::Power {
        paint_power(c, dpi, l);
        return;
    }
    if page == Page::Battery {
        if let Some(area) = l.summary {
            let mut status = SYSTEM_POWER_STATUS::default();
            // SAFETY: status is writable and lives through this synchronous call.
            let ok = unsafe { GetSystemPowerStatus(&mut status) }.is_ok();
            let source = match (ok, status.ACLineStatus) {
                (true, 1) => "Plugged in",
                (true, 0) => "On battery",
                _ => "Power source unknown",
            };
            let saver = if !ok { "Energy saver unavailable" } else if status.SystemStatusFlag == 1 {
                "Energy saver on"
            } else { "Energy saver off" };
            let line = battery_detail().as_ref().map(|d| battery_line(Some(d))).unwrap_or_else(|| "No battery reading".into());
            for (i, label) in [line.as_str(), source, saver].into_iter().enumerate() {
                let top = area.top + s(28) * i as i32;
                c.text(RECT { left: area.left + s(12), top, bottom: top + s(28), ..area }, label, DT_SINGLELINE | DT_VCENTER);
            }
        }
    }
    let devices = devices::rows(page);
    for (index, device) in devices.iter().enumerate() {
        let Some(rect) = rect_of(l, Target::Link(index)) else { continue };
        row_background(c, dpi, Target::Link(index), rect);
        c.set_text_color(text);
        c.text(RECT { left: rect.left + s(12), right: rect.right - s(12), ..rect },
            &devices::label(page, device), DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    }
    for (index, (label, _)) in detail_links(page).into_iter().enumerate() {
        let index = index + devices.len();
        let Some(rect) = rect_of(l, Target::Link(index)) else { continue };
        row_background(c, dpi, Target::Link(index), rect);
        c.set_text_color(text);
        let chevron = s(16);
        c.text(
            RECT { left: rect.left + s(12), right: rect.right - chevron - s(12), ..rect },
            label,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
        c.set_text_color(COLORREF(super::design::color::text_muted()));
        let mid = (rect.top + rect.bottom) / 2;
        c.glyph(
            RECT { left: rect.right - chevron - s(12), top: mid - chevron / 2, right: rect.right - s(12), bottom: mid - chevron / 2 + chevron },
            super::glyph::CHEVRON_RIGHT,
        );
    }
}

/// Rounding for a target's hover and focus ring: pills and round buttons
/// follow their own shape, everything else a small corner.
fn target_radius(target: Target, r: RECT, dpi: u32) -> i32 {
    let short = (r.bottom - r.top).min(r.right - r.left);
    match target {
        Target::Toggle(_)
        | Target::ToggleMore(_)
        | Target::Settings
        | Target::Lock
        | Target::Power
        | Target::Mute
        | Target::MediaPrev
        | Target::MediaPlayPause
        | Target::MediaNext => short / 2,
        _ => scaled(4, dpi),
    }
}

fn draw_focus(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout) {
    let (hover, focus, pressed) = INTERACTION.with(|i| {
        let i = i.borrow();
        (i.hover, i.focus, i.press.as_ref().map(|p| p.target).filter(|t| Some(*t) == i.hover))
    });
    if let Some(target) = pressed {
        if let Some(rect) = rect_of(l, target) {
            c.stroke_round_rect(rect, target_radius(target, rect, dpi), COLORREF(super::design::color::text()), scaled(2, dpi) as f32);
        }
    }
    // Hover lights things up (`raised`, `wash`, `row_background`); only
    // high contrast, whose palette has no tints, rings it instead. Focus
    // always gets the accent ring, so the keyboard's place is never lost.
    let hover = hover.filter(|t| {
        groveshell_ui_kit::runtime::high_contrast()
            && !matches!(t, Target::Link(_) | Target::Network(_) | Target::WifiRefresh | Target::WifiAll | Target::WifiSaved)
    });
    for (target, color) in [(hover, super::design::color::stroke()), (focus, super::design::color::accent())] {
        let Some(t) = target else { continue };
        if let Some(r) = rect_of(l, t) {
            c.stroke_round_rect(
                RECT { left: r.left + 1, top: r.top + 1, right: r.right - 1, bottom: r.bottom - 1 },
                target_radius(t, r, dpi),
                COLORREF(color),
                scaled(1, dpi).max(1) as f32,
            );
        }
    }
}

fn open_windows(hwnd: HWND, uri: &str) {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Shell::ShellExecuteW;
    // Only fixed settings, app and portal destinations reach the shell.
    hide_quick_settings(false);
    let result = unsafe { ShellExecuteW(hwnd, w!("open"), &HSTRING::from(uri), None, None, SW_SHOW) };
    if result.0 as isize <= 32 {
        tracing::warn!(uri, code = result.0 as isize, "Could not open Windows settings");
        if uri == "ms-availablenetworks:" {
            unsafe {
                ShellExecuteW(hwnd, w!("open"), w!("ms-settings:network-wifi"), None, None, SW_SHOW);
            }
        }
    }
}

fn password_page(hwnd: HWND, network: Option<Network>) {
    let focus = network.as_ref().map(|_| Target::WifiPassword);
    PASSWORD.with(|p| p.replace(network.map(PasswordEntry::new)));
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        i.focus = focus;
        i.hover = None;
        i.press = None;
        i.network_offset = 0;
        i.glows.clear();
    });
    retarget_height(hwnd);
    // SAFETY: the panel owns this input event.
    unsafe { let _ = InvalidateRect(hwnd, None, false); }
}

pub(crate) fn on_char(hwnd: HWND, unit: u16) {
    // TranslateMessage also posts a space for keyboard activation of
    // the network row. Only accept spaces pressed inside the field.
    if unit > 32 {
        edit_password(hwnd, unit);
    }
}

fn edit_password(hwnd: HWND, unit: u16) {
    if !INTERACTION.with(|i| i.borrow().focus == Some(Target::WifiPassword)) {
        return;
    }
    PASSWORD.with(|p| {
        if let Some(entry) = p.borrow_mut().as_mut() {
            entry.edit(unit);
        }
    });
    // SAFETY: no editor borrow spans invalidation.
    unsafe { let _ = InvalidateRect(hwnd, None, false); }
}

fn submit_password(hwnd: HWND) {
    let request = PASSWORD.with(|p| {
        let mut slot = p.borrow_mut();
        let entry = slot.as_mut()?;
        if entry.rejected {
            return None;
        }
        if entry.password.len() < 8 {
            entry.hint = "Password needs at least 8 characters.";
            return None;
        }
        Some(Action::Join(entry.network.id.clone(), std::mem::take(&mut entry.password), entry.automatic))
    });
    if let Some(action) = request {
        if control_state::request(action) {
            password_page(hwnd, None);
            return;
        }
        PASSWORD.with(|p| {
            if let Some(entry) = p.borrow_mut().as_mut() {
                entry.hint = "Wi-Fi is busy. Enter your password again.";
            }
        });
    }
    INTERACTION.with(|i| i.borrow_mut().focus = Some(Target::WifiPassword));
}

fn activate(hwnd: HWND, page: Page, target: Target) {
    match target {
        Target::Back if PASSWORD.with(|p| p.borrow().is_some()) => password_page(hwnd, None),
        Target::Back => change_page(hwnd, Page::Home),
        Target::Toggle(toggle) => {
            let s = control_state::snapshot();
            let action = match (toggle, toggle_state(toggle, &s)) {
                (_, None) => return,
                (Toggle::Wifi, Some(on)) => Action::Wifi(!on),
                (Toggle::Bluetooth, Some(on)) => Action::Bluetooth(!on),
                (Toggle::Theme, Some(_)) => Action::Theme,
                (Toggle::Airplane, Some(on)) => Action::Airplane(!on),
            };
            control_state::request(action);
        }
        Target::ToggleMore(toggle) => change_page(hwnd, page_for(toggle)),
        Target::Mute => toggle_mute(),
        Target::Volume => {}
        Target::SoundMore => change_page(hwnd, Page::Sound),
        Target::Settings => {
            hide_quick_settings(false);
            super::bar::open_settings_page(None);
        }
        Target::Lock => {
            hide_quick_settings(false);
            super::session_menu::execute(super::session_menu::SessionAction::Lock);
        }
        Target::Battery => change_page(hwnd, Page::Battery),
        Target::Power => change_page(hwnd, Page::Power),
        Target::Link(index) if page == Page::Power => {
            let Some(&(_, _, action)) = POWER_ROWS.get(index) else { return };
            // Anything that closes the user's apps takes a second click on
            // the same row, asked in place rather than in a dialog.
            let armed = INTERACTION.with(|i| i.borrow().armed);
            if needs_confirm(action) && armed != Some(action) {
                INTERACTION.with(|i| i.borrow_mut().armed = Some(action));
                return;
            }
            hide_quick_settings(false);
            super::session_menu::execute(action);
        }
        Target::Link(index) => {
            let rows = devices::rows(page);
            if let Some(row) = rows.get(index) {
                devices::activate(page, row.clone());
                retarget_height(hwnd);
            } else if let Some((_, uri)) = detail_links(page).get(index - rows.len()) {
                open_windows(hwnd, uri);
            }
        }
        Target::Network(index) => {
            if let Some(network) = visible_networks().get(index) {
                if network.connected {
                    control_state::request(Action::Disconnect);
                } else if !network.profile.is_empty() && network.connectable {
                    control_state::request(Action::Connect(network.id.clone(), network.profile.clone()));
                } else {
                    match network.setup() {
                        Setup::Personal => password_page(hwnd, Some(network.clone())),
                        Setup::Open => {
                            control_state::request(Action::Join(network.id.clone(), Secret::default(), false));
                        }
                        Setup::Windows => open_windows(hwnd, "ms-availablenetworks:"),
                    }
                }
            }
        }
        Target::WifiPassword => {}
        Target::WifiAutomatic => PASSWORD.with(|p| {
            if let Some(entry) = p.borrow_mut().as_mut() {
                entry.automatic = !entry.automatic;
            }
        }),
        Target::WifiCancel => password_page(hwnd, None),
        Target::WifiJoin => submit_password(hwnd),
        Target::WifiLogin => {
            if control_state::snapshot().login_network().is_some() {
                open_windows(hwnd, "http://www.msftconnecttest.com/redirect");
            }
        }
        Target::WifiRefresh => {
            control_state::request(Action::Scan);
        }
        Target::WifiAll => open_windows(hwnd, "ms-availablenetworks:"),
        Target::WifiSaved => open_windows(hwnd, "ms-settings:network-wifisettings"),
        Target::Brightness => {}
        Target::MediaPrev | Target::MediaPlayPause | Target::MediaNext => {
            let info = super::media::snapshot().unwrap_or_default();
            let command = match target {
                Target::MediaPrev if info.can_prev => super::media::MediaCommand::Prev,
                Target::MediaNext if info.can_next => super::media::MediaCommand::Next,
                Target::MediaPlayPause => super::media::MediaCommand::PlayPause,
                _ => return,
            };
            super::media::request(command);
        }
        Target::MediaOpen => {
            let Some(info) = super::media::snapshot() else { return };
            if !info.aumid.is_empty() {
                open_windows(hwnd, &format!("shell:AppsFolder\\{}", info.aumid));
            }
        }
    }
}

fn change_page(hwnd: HWND, page: Page) {
    PASSWORD.with(|p| p.replace(None));
    devices::enter(page);
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        if i.page != page {
            let from = i.page;
            i.transition = Some(PageTransition { from, forward: page != Page::Home, started: std::time::Instant::now() });
        }
        i.page = page;
        i.hover = None;
        i.glows.clear();
        devices::disarm();
        i.armed = None;
        // Not seeded: an accent ring around every detail page's back
        // button, whether or not the keyboard was in use, tells the user
        // nothing. Tab sets it.
        i.focus = None;
    });
    if page == Page::Wifi {
        control_state::request(Action::Scan);
    }
    retarget_height(hwnd);
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// Bit 30 of WM_KEYDOWN is set when the key was already down. A held
/// activation key must never count as a second confirmation.
fn repeated_activation(key: u32, flags: isize) -> bool {
    matches!(key, 13 | 32) && flags & (1 << 30) != 0
}

pub(crate) fn on_key(hwnd: HWND, key: u32, flags: isize) -> bool {
    if repeated_activation(key, flags) || INTERACTION.with(|i| i.borrow().press.is_some() && matches!(key, 13 | 32)) {
        return true;
    }
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
    let (page, focus) = INTERACTION.with(|i| {
        let i = i.borrow();
        (i.page, i.focus)
    });
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    match key {
        27 if PASSWORD.with(|p| p.borrow().is_some()) => password_page(hwnd, None),
        13 if focus == Some(Target::WifiPassword) => submit_password(hwnd),
        8 | 32 if focus == Some(Target::WifiPassword) => edit_password(hwnd, key as u16),
        8 if PASSWORD.with(|p| p.borrow().is_some()) => password_page(hwnd, None),
        33 | 34 if page == Page::Wifi => scroll_networks(hwnd, if key == 33 { -5 } else { 5 }),
        9 => {
            let order: Vec<Target> = current_layout(dpi).targets.into_iter().map(|(t, _)| t).collect();
            if order.is_empty() {
                return true;
            }
            let count = order.len();
            let backwards = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
            let at = focus.and_then(|f| order.iter().position(|t| *t == f));
            let next = match at {
                None => if backwards { count - 1 } else { 0 },
                Some(n) => (n + if backwards { count - 1 } else { 1 }) % count,
            };
            INTERACTION.with(|i| {
                let mut i = i.borrow_mut();
                devices::disarm();
                i.armed = None;
                i.focus = Some(order[next]);
            });
        }
        13 | 32 => {
            if let Some(target) = focus {
                activate(hwnd, page, target);
            }
        }
        37 | 39 | 36 | 35 if matches!(focus, Some(Target::Volume | Target::Brightness)) => {
            let step = |value: i32| -> u32 {
                match key {
                    36 => 0,
                    35 => 100,
                    37 => (value - 2).max(0) as u32,
                    _ => (value + 2).min(100) as u32,
                }
            };
            if focus == Some(Target::Volume) {
                set_volume_percent(step(get_volume_percent().unwrap_or(0) as i32));
            } else {
                want_brightness(step(shown_brightness(&control_state::snapshot()) as i32) as u8);
            }
        }
        27 | 8 if page != Page::Home => change_page(hwnd, Page::Home),
        _ => return false,
    }
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
    true
}

/// The networks currently on screen: a window of `MAX_NETWORK_ROWS` from
/// the scroll offset, clamped so a scan that removed entries never
/// leaves the window past the end.
fn visible_networks() -> Vec<super::wifi::Network> {
    let networks = control_state::snapshot().networks;
    let offset = INTERACTION
        .with(|i| i.borrow().network_offset)
        .min(networks.len().saturating_sub(MAX_NETWORK_ROWS));
    networks.into_iter().skip(offset).take(MAX_NETWORK_ROWS).collect()
}

/// The scroll offset after moving `delta` rows through `count` networks:
/// never before the first, never past the last full window.
fn scrolled_offset(offset: usize, delta: i32, count: usize) -> usize {
    (offset as i32 + delta).clamp(0, count.saturating_sub(MAX_NETWORK_ROWS) as i32) as usize
}

pub(crate) fn scroll_networks(hwnd: HWND, delta: i32) {
    let count = control_state::snapshot().networks.len();
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        if i.page == Page::Wifi {
            i.network_offset = scrolled_offset(i.network_offset, delta, count);
            i.hover = None;
            i.focus = Some(Target::Back);
        }
    });
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// The Wi-Fi page's status line, or nothing when the list speaks for
/// itself — in which case the line takes no room at all.
fn wifi_summary(snapshot: &control_state::Snapshot) -> String {
    if snapshot.network_error == Some(5) {
        "Windows requires location access to list networks.".into()
    } else if snapshot.wifi == Some(false) {
        "Wi-Fi is off.".into()
    } else if snapshot.network_error.is_some() {
        "Networks unavailable. Check your adapter in Windows.".into()
    } else if !snapshot.message.is_empty() {
        snapshot.message.clone()
    } else if snapshot.networks.is_empty() {
        "No networks found. Refresh to scan again.".into()
    } else {
        String::new()
    }
}

/// A list row: no fill at rest, the hover tint easing in under the
/// pointer, fully lit under the keyboard focus.
fn row_background(c: &mut dyn Canvas, dpi: u32, target: Target, rect: RECT) {
    let focused = INTERACTION.with(|i| i.borrow().focus == Some(target));
    let level = if focused { 1.0 } else { glow(target) };
    hover::wash(c, rect, scaled(4, dpi), super::design::color::surface_raised(), level);
}

fn masked_tail(len: usize) -> String {
    match len {
        0 => "Wi-Fi password".into(),
        1..=24 => "•".repeat(len),
        _ => format!("…{}", "•".repeat(24)),
    }
}

fn paint_networks(c: &mut dyn Canvas, dpi: u32, l: &PanelLayout, snapshot: &control_state::Snapshot) {
    let s = |v: i32| scaled(v, dpi);
    let flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
    let button = |c: &mut dyn Canvas, target, label: &str| {
        if let Some(r) = rect_of(l, target) {
            row_background(c, dpi, target, r);
            c.set_text_color(COLORREF(super::design::color::action_text()));
            c.text(r, label, flags | windows::Win32::Graphics::Gdi::DT_CENTER);
        }
    };
    if let Some(field) = rect_of(l, Target::WifiPassword) {
        let view = PASSWORD.with(|p| p.borrow().as_ref().map(|entry| {
            (entry.network.name.clone(), entry.password.len(), entry.hint, entry.automatic)
        }));
        if let Some((name, len, hint, automatic)) = view {
            c.set_text_color(COLORREF(super::design::color::text()));
            if let Some(r) = l.summary {
                c.text(r, &format!("Join {name}"), flags);
            }
            row_background(c, dpi, Target::WifiPassword, field);
            let count = RECT { left: field.right - s(78), right: field.right - s(10), ..field };
            c.text(RECT { left: field.left + s(10), right: count.left - s(4), ..field }, &masked_tail(len), flags);
            c.set_text_color(COLORREF(super::design::color::text_muted()));
            c.text(count, &format!("{len} / 63"), flags | windows::Win32::Graphics::Gdi::DT_RIGHT);
            if let Some(r) = l.message {
                c.text(r, hint, flags);
            }
            if let Some(row) = rect_of(l, Target::WifiAutomatic) {
                use super::design::color;
                row_background(c, dpi, Target::WifiAutomatic, row);
                let square = centered(RECT { right: row.left + s(36), ..row }, s(18));
                if automatic {
                    c.fill_round_rect(square, s(4), COLORREF(color::accent()));
                    c.set_text_color(COLORREF(color::accent_text()));
                    c.glyph(centered(square, s(14)), super::glyph::OK);
                } else {
                    c.stroke_round_rect(square, s(4), COLORREF(color::text_muted()), s(1) as f32);
                }
                c.set_text_color(COLORREF(color::text()));
                c.text(RECT { left: row.left + s(36), ..row }, "Connect automatically", flags);
            }
            button(c, Target::WifiCancel, "Cancel");
            button(c, Target::WifiJoin, "Connect");
        }
        return;
    }
    if let Some(n) = snapshot.login_network() {
        button(c, Target::WifiLogin, &format!("Open login in browser · {}", n.name));
    }
    let networks = visible_networks();
    if let Some(r) = l.summary {
        c.set_text_color(COLORREF(super::design::color::text_muted()));
        c.text(r, &wifi_summary(snapshot), DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    for (index, network) in networks.iter().enumerate() {
        let Some(rect) = rect_of(l, Target::Network(index)) else { continue };
        row_background(c, dpi, Target::Network(index), rect);
        // Signal as bars, and a padlock when the network is secured —
        // the two things Windows shows, in place of a "97%" readout.
        let glyph_box = s(16);
        let mid = (rect.top + rect.bottom) / 2;
        c.set_text_color(COLORREF(super::design::color::text()));
        c.glyph(
            RECT { left: rect.left + s(10), top: mid - glyph_box / 2, right: rect.left + s(10) + glyph_box, bottom: mid - glyph_box / 2 + glyph_box },
            signal_glyph(network.signal.min(255) as u8),
        );
        if network.secured {
            c.set_text_color(COLORREF(super::design::color::text_muted()));
            c.glyph(
                RECT { left: rect.left + s(28), top: mid - glyph_box / 2, right: rect.left + s(28) + glyph_box, bottom: mid - glyph_box / 2 + glyph_box },
                QS_LOCK_GLYPH,
            );
        }
        c.set_text_color(COLORREF(super::design::color::text()));
        let name = if network.name.is_empty() { "Hidden network" } else { &network.name };
        c.text(
            RECT { left: rect.left + s(48), right: rect.right - s(110), ..rect },
            name,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let detail = if network.connected {
            "Disconnect"
        } else if (!network.profile.is_empty() && network.connectable) || network.setup() != Setup::Windows {
            "Connect"
        } else {
            "Windows"
        };
        c.set_text_color(COLORREF(super::design::color::action_text()));
        c.text(
            RECT { left: rect.right - s(110), right: rect.right - s(10), ..rect },
            detail,
            DT_SINGLELINE | DT_VCENTER | windows::Win32::Graphics::Gdi::DT_RIGHT,
        );
    }
    for (target, label) in [(Target::WifiRefresh, "Refresh"), (Target::WifiAll, "All networks"), (Target::WifiSaved, "Saved networks")] {
        button(c, target, label);
    }
}

/// Resizes `hwnd` to `height`, keeping its top pinned under the bar.
fn set_height(hwnd: HWND, height: i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    // SAFETY: `hwnd` is a live, process-lifetime window. A zero height is
    // legal for `SetWindowPos`; the window is hidden by the caller once
    // the phase reaches `Hidden`.
    unsafe {
        let _ = SetWindowPos(hwnd, None, 0, 0, scaled(QS_WIDTH, dpi), height.max(0), SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn visible_height(hwnd: HWND) -> i32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindowVisible};
    let mut r = RECT::default();
    // SAFETY: plain queries into a local. A hidden panel keeps its old size.
    unsafe {
        if IsWindowVisible(hwnd).as_bool() && GetClientRect(hwnd, &mut r).is_ok() {
            return r.bottom;
        }
    }
    0
}

/// None means hide directly. Near the end of cubic ease-out the last
/// few pixels would otherwise linger for several compositor frames.
fn reveal_height(phase: super::flyout::FlyoutPhase, from: i32, full: i32, p: f32, cutoff: i32) -> Option<i32> {
    use super::flyout::FlyoutPhase::*;
    match phase {
        Hidden => None,
        Closing => {
            let h = (from as f32 * (1.0 - p)).round() as i32;
            (h > cutoff).then_some(h)
        }
        Opening => Some(from + ((full - from) as f32 * p).round() as i32),
        Open => Some(full),
    }
}

fn apply_reveal(hwnd: HWND, progress: f32) {
    // SAFETY: plain query on the flyout window.
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    let (phase, from) = INTERACTION.with(|i| {
        let i = i.borrow();
        (i.motion.phase, i.reveal_from)
    });
    let full = if matches!(phase, super::flyout::FlyoutPhase::Opening | super::flyout::FlyoutPhase::Open) {
        current_layout(dpi).height
    } else {
        0
    };
    if let Some(height) = reveal_height(phase, from, full, progress, scaled(3, dpi)) {
        set_height(hwnd, height);
    } else {
        // tick hides the HWND without resizing the visible acrylic backdrop.
        INTERACTION.with(|i| i.borrow_mut().motion.phase = super::flyout::FlyoutPhase::Hidden);
    }
}

pub(crate) fn mouse_leave(hwnd: HWND) {
    INTERACTION.with(|i| i.borrow_mut().hover = None);
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

pub(crate) fn tick(hwnd: HWND) {
    let changed = control_state::poll();
    if changed {
        brightness_landed();
    }
    // A track starting or a player closing adds or removes the media card.
    let devices_changed = devices::poll();
    if devices_changed {
        INTERACTION.with(|i| {
            let mut i = i.borrow_mut();
            if matches!(i.focus, Some(Target::Link(_))) { i.focus = None; }
            i.press = None;
        });
    }
    let changed = super::media::poll() | changed | devices_changed;
    let progress = INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        if !i.motion.is_animating() {
            return None;
        }
        Some(i.motion.tick(std::time::Instant::now()))
    });
    let duration = super::design::motion::effective_ms(super::design::motion::FAST_MS).max(1) as f32;
    let tween = INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        let tw = i.tween?;
        let t = tw.started.elapsed().as_millis() as f32 / duration;
        if t >= 1.0 {
            i.tween = None;
        }
        Some(tween_height(tw.from, tw.to, t))
    });
    // Hover glows and a page transition both ease frame by frame.
    let animating = INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        let target = i.hover;
        let glowing = hover::step_glows(&mut i.glows, target, hover::frame_step());
        let sliding = i.transition.is_some();
        if i.transition.is_some_and(|tr| page_progress(tr) >= 1.0) {
            i.transition = None;
        }
        glowing || sliding
    });
    unsafe {
        if let Some(p) = progress {
            apply_reveal(hwnd, p);
        } else if let Some(h) = tween {
            set_height(hwnd, h);
        }
        if animating {
            let _ = InvalidateRect(hwnd, None, false);
        }
        if INTERACTION.with(|i| !i.borrow().motion.is_visible()) {
            let _ = KillTimer(hwnd, QS_TIMER_ID);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if changed {
            // A message appearing or the network list changing can change
            // how tall the page is.
            if INTERACTION.with(|i| i.borrow().motion.is_visible()) {
                retarget_height(hwnd);
            }
            let _ = InvalidateRect(hwnd, None, false);
            super::bar::refresh_bar_indicator();
        }
    }
}

pub(crate) fn get_volume_percent() -> Option<u32> {
    with_volume(|v| unsafe { v.GetMasterVolumeLevelScalar() })
        .map(|scalar| (scalar * 100.0).round() as u32)
}

pub(crate) fn get_mute() -> Option<bool> {
    with_volume(|v| unsafe { v.GetMute() }).map(|b| b.as_bool())
}

/// Sets the absolute volume level — the slider drags to a position,
/// not a delta.
pub(crate) fn set_volume_percent(percent: u32) {
    let next = percent.min(100) as f32 / 100.0;
    // SAFETY: no preconditions beyond `with_volume`'s own.
    let _ = with_volume(|v| unsafe { v.SetMasterVolumeLevelScalar(next, std::ptr::null()) });
}

pub(crate) fn toggle_mute() {
    let Some(muted) = get_mute() else {
        return;
    };
    // SAFETY: no preconditions beyond `with_volume`'s own.
    let _ = with_volume(|v| unsafe { v.SetMute(!muted, std::ptr::null()) });
}

/// Buttons commit on release. Sliders follow the pointer immediately.
pub(crate) fn on_quick_settings_mouse_down(hwnd: HWND, x: i32, y: i32) {
    // SAFETY: hwnd is the panel receiving this event.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let Some(press) = button_at(dpi, x, y) else { return };
    let target = press.target;
    let slider = matches!(target, Target::Volume | Target::Brightness);
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        if i.focus != Some(target) {
            devices::disarm();
            i.armed = None;
        }
        i.focus = Some(target);
        i.hover = Some(target);
        i.drag = slider.then_some(target);
        i.press = (!slider).then_some(press);
    });
    // SAFETY: capture may reenter the window procedure. No borrow is held.
    unsafe {
        let _ = SetCapture(hwnd);
        if GetCapture() != hwnd {
            capture_lost(hwnd);
            return;
        }
        let _ = InvalidateRect(hwnd, None, false);
    }
    if slider {
        if let Some(row) = rect_of(&current_layout(dpi), target) {
            apply_slider_drag(target, row, dpi, x);
        }
    }
}

pub(crate) fn on_quick_settings_mouse_move(hwnd: HWND, x: i32, y: i32) {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let l = current_layout(dpi);
    let next = super::qs_layout::hit(&l, x, y);
    let changed = INTERACTION.with(|i| std::mem::replace(&mut i.borrow_mut().hover, next) != next);
    if changed {
        // SAFETY: invalidate the panel receiving this mouse event.
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
        let mut tracking = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        let _ = TrackMouseEvent(&mut tracking);
    }
    let Some(slider) = INTERACTION.with(|i| i.borrow().drag) else {
        return;
    };
    if let Some(row) = rect_of(&l, slider) {
        apply_slider_drag(slider, row, dpi, x);
    }
    // SAFETY: `hwnd` is a valid, process-lifetime window.
    unsafe {
        let _ = InvalidateRect(hwnd, None, true);
    }
}

fn finish_press(released: Option<Press>) -> Option<Press> {
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        i.drag = None;
        let pressed = i.press.take()?;
        if released.as_ref() == Some(&pressed) {
            Some(pressed)
        } else {
            i.focus = None;
            devices::disarm();
            i.armed = None;
            None
        }
    })
}

pub(crate) fn capture_lost(hwnd: HWND) {
    finish_press(None);
    mouse_leave(hwnd);
}

pub(crate) fn on_quick_settings_mouse_up(hwnd: HWND, x: i32, y: i32) {
    // SAFETY: never release a different window's capture.
    let dpi = unsafe {
        if GetCapture() != hwnd {
            capture_lost(hwnd);
            return;
        }
        GetDpiForWindow(hwnd).max(96)
    };
    let released = button_at(dpi, x, y);
    let hover = released.as_ref().map(|p| p.target);
    let click = finish_press(released);
    // SAFETY: clear the press first. ReleaseCapture sends WM_CAPTURECHANGED.
    unsafe {
        let _ = ReleaseCapture();
        let _ = InvalidateRect(hwnd, None, false);
    }
    INTERACTION.with(|i| i.borrow_mut().hover = hover);
    if let Some(press) = click {
        activate(hwnd, press.page, press.target);
    }
}

/// Where along `slider_track` the pointer is, as a percentage — the same
/// run the thumb is drawn on, so a drag lands under the pointer.
fn slider_percent(row: RECT, dpi: u32, x: i32) -> u32 {
    let (left, right) = slider_track(row, dpi);
    let width = (right - left).max(1);
    ((x - left) as f64 / width as f64 * 100.0).round().clamp(0.0, 100.0) as u32
}

fn apply_slider_drag(slider: Target, row: RECT, dpi: u32, x: i32) {
    let percent = slider_percent(row, dpi, x);
    if slider == Target::Brightness {
        want_brightness(percent as u8);
    } else {
        set_volume_percent(percent);
    }
}

/// Whether the pointer is over something a click activates, for the hand
/// cursor. Hit-tested here rather than read from `hover`, which only
/// updates on the mouse move that follows the cursor query. Sliders keep
/// the arrow, as Windows' own do.
pub(crate) fn wants_hand(hwnd: HWND) -> bool {
    let mut pt = POINT::default();
    // SAFETY: plain queries against our own window.
    let ok = unsafe { GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() };
    if !ok {
        return false;
    }
    // SAFETY: plain query on a live window.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    super::qs_layout::hit(&current_layout(dpi), pt.x, pt.y).is_some_and(|t| !matches!(t, Target::Volume | Target::Brightness))
}

/// Mirrors [`hide_calendar`] for the Quick Settings flyout.
pub(crate) fn hide_quick_settings(restore_focus: bool) {
    PASSWORD.with(|p| p.replace(None));
    devices::enter(Page::Home);
    let result = STATE.with(|s| {
        let mut state_ref = s.borrow_mut();
        let state = state_ref.as_mut()?;
        if !state.quick_settings_open {
            return None;
        }
        state.quick_settings_open = false;
        Some((state.quick_settings_hwnd, state.previous_foreground))
    });
    let Some((hwnd, previous)) = result else {
        return;
    };
    // SAFETY: see `hide_calendar`.
    unsafe {
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
        let from = visible_height(hwnd);
        let animating = INTERACTION.with(|i| {
            let mut i = i.borrow_mut();
            i.drag = None;
            i.press = None;
            i.tween = None;
            i.reveal_from = from;
            i.motion.close();
            super::media::set_active(false);
            i.motion.is_animating()
        });
        if animating {
            SetTimer(hwnd, QS_TIMER_ID, super::design::motion::FRAME_INTERVAL_MS, None);
        } else {
            let _ = KillTimer(hwnd, QS_TIMER_ID);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if restore_focus && !previous.0.is_null() {
            let _ = SetForegroundWindow(previous);
        }
    }
}

pub(crate) fn toggle_quick_settings(bar: HWND, monitor: &str) {
    let info = STATE.with(|s| {
        s.borrow().as_ref().map(|st| (st.quick_settings_hwnd, st.quick_settings_open))
    });
    let Some((hwnd, is_open)) = info else {
        return;
    };

    if is_open {
        hide_quick_settings(true);
        return;
    }

    hide_calendar(false);
    close_overview(monitor, None);
    super::notifications::banners::clear();
    if !super::flyout::Panel::ControlCenter.anchor(hwnd, bar) {
        return;
    }

    // SAFETY: no preconditions.
    let previous_foreground = unsafe { GetForegroundWindow() };
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            state.previous_foreground = previous_foreground;
            state.quick_settings_open = true;
        }
    });

    control_state::request(Action::Refresh);
    super::media::set_active(true);
    let from = visible_height(hwnd);
    INTERACTION.with(|i| {
        let mut i = i.borrow_mut();
        i.page = Page::Home;
        i.network_offset = 0;
        i.focus = None;
        i.hover = None;
        i.tween = None;
        i.glows.clear();
        i.transition = None;
        devices::disarm();
        i.armed = None;
        i.reveal_from = from;
        i.motion.open();
    });
    // SAFETY: `hwnd` is a valid, process-lifetime window.
    unsafe {
        // Start the unroll at its first frame so the window is never shown
        // at full height for one frame before the animation takes over
        // (spec §3.4). With reduced motion the flyout is already `Open`,
        // so this is the full height immediately.
        apply_reveal(hwnd, 0.0);
        SetTimer(hwnd, QS_TIMER_ID, super::design::motion::FRAME_INTERVAL_MS, None);
        let _ = InvalidateRect(hwnd, None, true);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dismissal_uses_visible_height_and_hides_before_the_last_strip() {
        use super::super::flyout::FlyoutPhase::*;
        assert_eq!(reveal_height(Closing, 180, 500, 0.0, 3), Some(180));
        assert_eq!(reveal_height(Closing, 180, 600, 0.5, 3), Some(90));
        assert_eq!(reveal_height(Opening, 90, 500, 0.0, 3), Some(90));
        assert_eq!(reveal_height(Closing, 180, 500, 0.99, 3), None);
        assert_eq!(reveal_height(Hidden, 180, 500, 1.0, 3), None);
        assert_eq!(reveal_height(Open, 0, 500, 0.0, 3), Some(500));
    }

    fn example_snapshot() -> control_state::Snapshot {
        control_state::Snapshot {
            wifi: Some(true),
            bluetooth: Some(false),
            airplane: Some(false),
            light: Some(false),
            brightness: Some(80),
            networks: (0..7)
                .map(|index| super::super::wifi::Network {
                    id: NetworkId::example(index as u8, index != 2),
                    name: ["Home network", "Cafe & bakery", "Guest Wi-Fi", "Office", "Studio", "Workshop", "Other network"][index]
                        .into(),
                    profile: if index == 0 { "Home network".into() } else { String::new() },
                    connected: index == 0,
                    signal: 90 - index as u32 * 10,
                    secured: index != 2,
                    connectable: true,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn detail(percent: u8, charging: bool, seconds_left: Option<u32>) -> BatteryDetail {
        BatteryDetail { percent, charging, plugged_in: charging, seconds_left }
    }

    #[test]
    fn reordered_devices_cancel_a_press_and_leave_room_for_settings() {
        let page = Page::Sound;
        INTERACTION.with(|i| i.borrow_mut().page = page);
        let mut names = ["Speakers", "USB headset", "Display", "Headphones", "HDMI"];
        devices::set_test_devices(page, &names);
        let l = current_layout(144);
        assert!(l.height <= scaled(QS_MAX_HEIGHT, 144));
        assert!(rect_of(&l, Target::Link(7)).is_some());
        let r = rect_of(&l, Target::Link(1)).unwrap();
        let press = button_at(144, r.left + 1, r.top + 1).unwrap();
        names.swap(1, 2);
        devices::set_test_devices(page, &names);
        assert_ne!(button_at(144, r.left + 1, r.top + 1).unwrap(), press);
        devices::enter(Page::Home);
        INTERACTION.with(|i| i.borrow_mut().page = Page::Home);
    }

    #[test]
    fn footer_battery_and_label_share_a_center_at_fractional_scales() {
        for dpi in [96, 120, 144, 168, 192, 240] {
            for height in [31, 32, 37] {
                let row = RECT { left: 10, top: 17, right: 350, bottom: 17 + scaled(height, dpi) };
                let (icon, text) = battery_footer_rects(row, dpi);
                assert!((icon.top + icon.bottom - text.top - text.bottom).abs() <= 1);
                assert_eq!(text.left - icon.right, scaled(8, dpi));
                assert!(icon.top >= row.top && icon.bottom <= row.bottom);
            }
        }
    }

    #[test]
    fn battery_line_reads_like_windows() {
        assert_eq!(battery_line(Some(&detail(82, false, Some(13200)))), "82% · 3 h 40 min left");
        assert_eq!(battery_line(Some(&detail(82, false, Some(1500)))), "82% · 25 min left");
        assert_eq!(battery_line(Some(&detail(82, true, Some(1500)))), "82% · Charging");
        assert_eq!(battery_line(Some(&detail(15, false, Some(1500)))), "15% · Low battery");
        assert_eq!(battery_line(Some(&detail(82, false, None))), "82%");
        assert_eq!(battery_line(None), "On AC power");
    }

    #[test]
    fn wifi_status_names_the_connected_network() {
        let mut snap = example_snapshot();
        assert_eq!(toggle_status(Toggle::Wifi, &snap), "Home network");
        snap.networks.iter_mut().for_each(|n| n.connected = false);
        assert_eq!(toggle_status(Toggle::Wifi, &snap), "Not connected");
        snap.wifi = Some(false);
        assert_eq!(toggle_status(Toggle::Wifi, &snap), "Off");
        snap.wifi = None;
        assert_eq!(toggle_status(Toggle::Wifi, &snap), "No adapter");
        assert_eq!(toggle_status(Toggle::Bluetooth, &snap), "Off");
        assert_eq!(toggle_status(Toggle::Theme, &snap), "On");
        snap.airplane = None;
        assert_eq!(toggle_status(Toggle::Airplane, &snap), "Unavailable");
    }

    #[test]
    fn a_slider_drag_lands_where_the_thumb_is_drawn() {
        for dpi in [96, 144, 192] {
            let row = RECT { left: 100, top: 0, right: 300, bottom: 36 };
            let (left, right) = slider_track(row, dpi);
            assert_eq!(slider_percent(row, dpi, left), 0);
            assert_eq!(slider_percent(row, dpi, right), 100);
            assert_eq!(slider_percent(row, dpi, row.left), 0, "the inset before the track clamps to 0");
            assert_eq!(slider_percent(row, dpi, (left + right) / 2), 50);
        }
    }

    #[test]
    fn network_list_clamps_when_a_scan_removes_entries() {
        control_state::set_test_snapshot(example_snapshot());
        INTERACTION.with(|i| i.borrow_mut().network_offset = 100);
        assert_eq!(visible_networks().len(), MAX_NETWORK_ROWS);
        assert_eq!(visible_networks().last().unwrap().name, "Other network");
        control_state::set_test_snapshot(control_state::Snapshot::default());
        assert!(visible_networks().is_empty());
        INTERACTION.with(|i| i.borrow_mut().network_offset = 0);
    }

    #[test]
    fn tween_starts_at_from_and_lands_on_to() {
        assert_eq!(tween_height(100, 300, 0.0), 100);
        assert_eq!(tween_height(100, 300, 1.0), 300);
        assert_eq!(tween_height(100, 300, 2.0), 300);
        let steps: Vec<i32> = (0..=10).map(|n| tween_height(100, 300, n as f32 / 10.0)).collect();
        assert!(steps.windows(2).all(|w| w[0] <= w[1]), "{steps:?}");
    }

    #[test]
    fn tween_can_shrink() {
        assert_eq!(tween_height(300, 100, 1.0), 100);
        let steps: Vec<i32> = (0..=10).map(|n| tween_height(300, 100, n as f32 / 10.0)).collect();
        assert!(steps.windows(2).all(|w| w[0] >= w[1]), "{steps:?}");
    }

    #[test]
    fn a_page_change_mid_reveal_targets_the_new_page() {
        let snap = example_snapshot();
        for dpi in [96, 144] {
            let wifi = next_target_height(dpi, Page::Wifi, &snap);
            assert_eq!(wifi, layout(dpi, Page::Wifi, presence(Page::Wifi, &snap)).height);
            assert_ne!(wifi, scaled(QS_MAX_HEIGHT, dpi));
            assert_ne!(wifi, next_target_height(dpi, Page::Home, &snap));
        }
    }

    #[test]
    fn a_fast_drag_ends_on_the_last_value() {
        // Nothing in flight: the first value goes straight out.
        assert_eq!(next_send(None, Some(10), None), Some(10));
        // 20, 30, 40 arrive while 10 is still being applied: hold them.
        assert_eq!(next_send(Some(10), Some(40), Some(10)), None);
        // 10 lands: only the latest wanted value is sent, not 20 or 30.
        assert_eq!(next_send(None, Some(40), Some(10)), Some(40));
        // 40 lands and nothing newer is wanted: done.
        assert_eq!(next_send(None, Some(40), Some(40)), None);
        assert_eq!(next_send(None, None, None), None);
    }

    #[test]
    fn brightness_row_appears_only_when_supported() {
        let mut snap = example_snapshot();
        snap.brightness = None;
        assert!(!presence(Page::Home, &snap).brightness);
        snap.brightness = Some(50);
        assert!(presence(Page::Home, &snap).brightness);
        assert!(rect_of(&layout(96, Page::Home, presence(Page::Home, &snap)), Target::Brightness).is_some());
    }

    fn track() -> super::super::media::MediaInfo {
        super::super::media::MediaInfo {
            title: "A song with a really quite remarkably long title".into(),
            artist: "Artist".into(),
            app: "Spotify".into(),
            playing: true,
            can_prev: true,
            can_next: true,
            ..Default::default()
        }
    }

    #[test]
    fn media_card_follows_the_session() {
        let snap = example_snapshot();
        for dpi in [96, 144] {
            super::super::media::set_test_snapshot(Some(track()));
            let with = layout(dpi, Page::Home, presence(Page::Home, &snap));
            assert!(rect_of(&with, Target::MediaOpen).is_some());
            super::super::media::set_test_snapshot(None);
            let without = layout(dpi, Page::Home, presence(Page::Home, &snap));
            assert!(rect_of(&without, Target::MediaOpen).is_none());
            assert_eq!(without.height + scaled(12, dpi) + scaled(64, dpi), with.height);
        }
    }

    #[test]
    fn media_subtitle_skips_a_missing_artist() {
        let mut info = track();
        assert_eq!(media_subtitle(&info), "Artist · Spotify");
        info.artist.clear();
        assert_eq!(media_subtitle(&info), "Spotify");
    }

    #[test]
    fn long_titles_stay_inside_the_card() {
        super::super::media::set_test_snapshot(Some(track()));
        let l = layout(96, Page::Home, presence(Page::Home, &example_snapshot()));
        assert!(rect_of(&l, Target::MediaOpen).unwrap().right <= rect_of(&l, Target::MediaPrev).unwrap().left);
        super::super::media::set_test_snapshot(None);
    }

    #[test]
    fn scrolling_stops_at_the_last_window() {
        assert_eq!(scrolled_offset(0, 100, 12), 12 - MAX_NETWORK_ROWS);
        assert_eq!(scrolled_offset(3, -100, 12), 0);
        assert_eq!(scrolled_offset(0, 5, 4), 0, "a list that fits never scrolls");
    }

    #[test]
    fn the_wifi_summary_only_asks_for_room_when_it_has_something_to_say() {
        let mut snap = example_snapshot();
        assert!(!presence(Page::Wifi, &snap).summary);
        snap.wifi = Some(false);
        assert!(presence(Page::Wifi, &snap).summary);
    }

    #[test]
    fn button_release_requires_the_original_control_and_page() {
        for dpi in [96, 144, 192] {
            INTERACTION.with(|i| i.borrow_mut().page = Page::Power);
            let l = current_layout(dpi);
            let point = |t| {
                let r = rect_of(&l, t).unwrap();
                ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
            };
            let (x, y) = point(Target::Link(2));
            let (other_x, other_y) = point(Target::Link(1));
            let press = || {
                let button = button_at(dpi, x, y).unwrap();
                INTERACTION.with(|i| i.borrow_mut().press = Some(button));
            };
            press();
            assert!(finish_press(button_at(dpi, -1, y)).is_none());
            press();
            assert!(finish_press(button_at(dpi, other_x, other_y)).is_none());
            press();
            assert!(finish_press(None).is_none());
            assert!(finish_press(button_at(dpi, x, y)).is_none());
            press();
            assert_eq!(finish_press(button_at(dpi, x, y)).unwrap().target, Target::Link(2));
            press();
            INTERACTION.with(|i| i.borrow_mut().page = Page::Theme);
            assert!(finish_press(button_at(dpi, x, y)).is_none());
        }
    }

    #[test]
    fn automatic_wifi_is_an_opt_in_for_one_network() {
        let mut networks = example_snapshot().networks;
        PASSWORD.with(|p| p.replace(Some(PasswordEntry::new(networks.remove(1)))));
        let checked = || PASSWORD.with(|p| p.borrow().as_ref().unwrap().automatic);
        assert!(!checked());
        activate(HWND::default(), Page::Wifi, Target::WifiAutomatic);
        assert!(checked());
        activate(HWND::default(), Page::Wifi, Target::WifiAutomatic);
        assert!(!checked());
        activate(HWND::default(), Page::Wifi, Target::WifiAutomatic);
        PASSWORD.with(|p| p.replace(Some(PasswordEntry::new(networks.remove(2)))));
        assert!(!checked());
        PASSWORD.with(|p| p.replace(None));
    }

    #[test]
    fn password_overflow_keeps_the_valid_input_and_blocks_truncated_submission() {
        let mut entry = PasswordEntry::new(example_snapshot().networks.remove(1));
        for _ in 0..64 { entry.edit(65); }
        assert_eq!(entry.password.len(), 63);
        assert!(entry.rejected);
        assert_eq!(masked_tail(63), format!("…{}", "•".repeat(24)));
        entry.edit(8);
        assert!(!entry.rejected);
        assert_eq!(entry.password.len(), 63);
        entry.edit(8);
        assert_eq!(entry.password.len(), 62);
        entry.edit(233);
        assert!(entry.rejected);
        assert_eq!(entry.password.len(), 62);
    }

    #[test]
    fn wifi_login_waits_for_a_switch_to_finish() {
        let mut snap = example_snapshot();
        snap.connecting = true;
        assert!(snap.login_network().is_none());
        assert!(!presence(Page::Wifi, &snap).wifi_connected);
        snap.networks[0].connected = false;
        snap.networks[1].connected = true;
        snap.connecting = false;
        assert_eq!(snap.login_network().unwrap().name, "Cafe & bakery");
    }

    #[test]
    fn wifi_login_release_requires_the_same_connected_network() {
        let mut snap = example_snapshot();
        control_state::set_test_snapshot(snap.clone());
        INTERACTION.with(|i| i.borrow_mut().page = Page::Wifi);
        let r = rect_of(&current_layout(96), Target::WifiLogin).unwrap();
        let at = || button_at(96, r.left + 5, r.top + 5);
        let original = at().unwrap();
        INTERACTION.with(|i| i.borrow_mut().press = Some(original));
        snap.networks[0].connected = false;
        snap.networks[1].connected = true;
        control_state::set_test_snapshot(snap);
        assert!(finish_press(at()).is_none());
    }

    #[test]
    fn wifi_scan_cannot_switch_the_network_under_a_press() {
        let mut snap = example_snapshot();
        control_state::set_test_snapshot(snap.clone());
        INTERACTION.with(|i| i.borrow_mut().page = Page::Wifi);
        let r = rect_of(&current_layout(96), Target::Network(0)).unwrap();
        let at = || button_at(96, r.left + 5, r.top + 5);
        let original = at().unwrap();
        INTERACTION.with(|i| i.borrow_mut().press = Some(original));
        snap.networks.swap(0, 1);
        control_state::set_test_snapshot(snap);
        assert!(finish_press(at()).is_none());
    }

    #[test]
    fn power_rows_fill_the_power_page() {
        let snap = example_snapshot();
        let l = layout(96, Page::Power, presence(Page::Power, &snap));
        for index in 0..POWER_ROWS.len() {
            assert!(rect_of(&l, Target::Link(index)).is_some());
        }
        assert!(rect_of(&l, Target::Link(POWER_ROWS.len())).is_none());
    }

    #[test]
    fn holding_an_activation_key_cannot_confirm_a_power_action() {
        for key in [13, 32] {
            let events = [1, (1 << 30) | 1, (1 << 30) | 5];
            assert_eq!(events.iter().filter(|&&flags| !repeated_activation(key, flags)).count(), 1);
            assert!(!repeated_activation(key, 1), "a new physical press is accepted");
        }
        for key in [9, 37, 39] {
            assert!(!repeated_activation(key, 1 << 30), "navigation and sliders can repeat");
        }
    }

    #[test]
    fn only_destructive_power_rows_ask_twice() {
        for (_, _, action) in POWER_ROWS {
            assert_eq!(needs_confirm(action), !armed_label(action).is_empty(), "{action:?}");
        }
    }

    #[test]
    fn each_signal_bucket_has_its_own_glyph() {
        // One sample per bucket: all four must look different, or the
        // bars stop carrying information.
        let glyphs: Vec<&str> = [10, 35, 60, 90].iter().map(|p| signal_glyph(*p)).collect();
        for (i, a) in glyphs.iter().enumerate() {
            for b in glyphs.iter().skip(i + 1) {
                assert_ne!(a, b, "two buckets share a glyph: {glyphs:?}");
            }
        }
    }

    #[test]
    fn the_bucket_boundaries_fall_where_they_are_documented() {
        assert_eq!(signal_glyph(0), signal_glyph(24));
        assert_ne!(signal_glyph(24), signal_glyph(25));
        assert_eq!(signal_glyph(25), signal_glyph(49));
        assert_ne!(signal_glyph(49), signal_glyph(50));
        assert_eq!(signal_glyph(50), signal_glyph(74));
        assert_ne!(signal_glyph(74), signal_glyph(75));
    }

    #[test]
    fn an_out_of_range_strength_still_resolves() {
        assert_eq!(signal_glyph(100), signal_glyph(255));
    }

    #[test]
    #[ignore = "Exports real GDI renderings for visual inspection; no shell or system-setting changes"]
    fn render_control_center_previews() {
        use windows::Win32::Graphics::{Gdi::*, GdiPlus::*};
        control_state::set_test_snapshot(example_snapshot());
        super::super::media::set_test_snapshot(Some(track()));
        // SAFETY: this fixture owns its memory DC and bitmap, keeps the
        // selected bitmap alive through rendering/copying, then deselects it.
        unsafe {
            let mut token = 0;
            let input = GdiplusStartupInput { GdiplusVersion: 1, ..Default::default() };
            GdiplusStartup(&mut token, &input, std::ptr::null_mut());
            for (name, page) in [
                ("home", Page::Home),
                ("wifi", Page::Wifi),
                ("wifi-password", Page::Wifi),
                ("wifi-automatic", Page::Wifi),
                ("bluetooth", Page::Bluetooth),
                ("appearance", Page::Theme),
                ("radios", Page::Airplane),
                ("sound", Page::Sound),
                ("battery", Page::Battery),
                ("power", Page::Power),
            ] {
                if matches!(page, Page::Bluetooth | Page::Sound) {
                    let names = if page == Page::Sound {
                        ["Speakers (High Definition Audio)", "Studio Headphones", "Display Audio"]
                    } else {
                        ["Wireless Keyboard", "Studio Headphones", "Mouse"]
                    };
                    devices::set_test_devices(page, &names);
                }
                let password = matches!(name, "wifi-password" | "wifi-automatic");
                PASSWORD.with(|p| p.replace(password.then(|| {
                    let mut entry = PasswordEntry::new(example_snapshot().networks.remove(1));
                    entry.automatic = name == "wifi-automatic";
                    entry
                })));
                INTERACTION.with(|i| {
                    let mut i = i.borrow_mut();
                    i.page = page;
                    i.focus = password.then_some(Target::WifiPassword);
                });
                for dpi in [96, 144, 192] {
                    let width = scaled(QS_WIDTH, dpi);
                    let height = current_layout(dpi).height;
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: 40,
                            biWidth: width,
                            biHeight: -height,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let dc = CreateCompatibleDC(None);
                    let mut bits = std::ptr::null_mut();
                    let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                    let old = SelectObject(dc, bitmap);
                    render_panel(&mut crate::imp::canvas::GdiCanvas::new(dc, dpi), dpi);
                    let _ = GdiFlush();
                    let size = (width * height * 4) as usize;
                    let mut bytes = Vec::new();
                    bytes.extend_from_slice(b"BM");
                    bytes.extend_from_slice(&((54 + size) as u32).to_le_bytes());
                    bytes.extend_from_slice(&[0; 4]);
                    bytes.extend_from_slice(&54u32.to_le_bytes());
                    bytes.extend_from_slice(std::slice::from_raw_parts(&info.bmiHeader as *const _ as *const u8, 40));
                    bytes.extend_from_slice(std::slice::from_raw_parts(bits as *const u8, size));
                    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join(format!("../../target/control-center-{name}-{dpi}.bmp"));
                    std::fs::write(path, bytes).unwrap();
                    SelectObject(dc, old);
                    let _ = DeleteObject(bitmap);
                    let _ = DeleteDC(dc);
                }
            }
        }
    }
}
