//! Native toast positioning and a calendar-scoped Windows feed.
mod scroll;

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Foundation::{AsyncStatus, Collections::IVectorView, IAsyncOperation};
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    InvalidateRect, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
};
use windows::Win32::UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*};
use windows::UI::Notifications::{
    Management::{
        UserNotificationListener as Listener, UserNotificationListenerAccessStatus as Access,
    },
    NotificationKinds, UserNotification,
};

use super::{
    calendar::{self, CalLayout},
    canvas::Canvas,
    design::{color, typography},
    state::{scaled, STATE},
};

fn banner_origin(bar: RECT, width: i32, gap: i32) -> Option<(i32, i32)> {
    let span = bar.right - bar.left;
    (width > 0 && width <= span).then(|| (bar.left + (span - width) / 2, bar.bottom + gap))
}

/// Only move known shell toast hosts. Other CoreWindows include system
/// dialogs and the notification center itself. Leave unknown locales alone.
pub(super) fn position_banner(hwnd: HWND, retry: bool) {
    // SAFETY: queries on a foreign HWND may fail if the banner has expired.
    // The asynchronous move preserves focus, size and stacking order.
    unsafe {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf) as usize;
        if !buf[..n]
            .iter()
            .copied()
            .eq("Windows.UI.Core.CoreWindow".encode_utf16())
        {
            return;
        }
        let n = GetWindowTextW(hwnd, &mut buf) as usize;
        let title = String::from_utf16_lossy(&buf[..n]).to_lowercase();
        if !matches!(
            title.as_str(),
            "new notification"
                | "neue benachrichtigung"
                | "nouvelle notification"
                | "nueva notificación"
                | "nuova notifica"
                | "新通知"
                | "新しい通知"
        ) {
            return;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Some(path) = super::app_icons::process_path(pid) else {
            return;
        };
        if !matches!(
            path.rsplit('\\')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "shellexperiencehost.exe" | "shellhost.exe"
        ) {
            return;
        }
        let Some(bar) = STATE.with(|s| {
            let state = s.try_borrow().ok()?;
            let st = state.as_ref()?;
            (!st.calendar_open).then_some(st.primary_bar_hwnd)
        }) else {
            return;
        };
        // The shell can set its final bounds after EVENT_OBJECT_SHOW.
        // Recheck once after the entrance animation, never fight it in a loop.
        if !retry {
            BANNER.with(|b| b.set(hwnd));
            SetTimer(bar, BANNER_TIMER, 300, None);
        } else if !IsWindowVisible(hwnd).as_bool() {
            return;
        }
        let mut bounds = RECT::default();
        let mut toast = RECT::default();
        if GetWindowRect(bar, &mut bounds).is_err() || GetWindowRect(hwnd, &mut toast).is_err() {
            return;
        }
        let gap = scaled(6, GetDpiForWindow(bar).max(96));
        if let Some((x, y)) = banner_origin(bounds, toast.right - toast.left, gap) {
            if (toast.left, toast.top) == (x, y) {
                return;
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
            );
        }
    }
}

pub(super) const BANNER_TIMER: usize = 0x4e53;
thread_local! {
    static BANNER: std::cell::Cell<HWND> = std::cell::Cell::new(HWND::default());
}

pub(super) fn retry_banner(bar: HWND) {
    // SAFETY: this is the bar that received the timer message.
    unsafe {
        let _ = KillTimer(bar, BANNER_TIMER);
    }
    let hwnd = BANNER.with(|b| b.take());
    if !hwnd.0.is_null() {
        position_banner(hwnd, true);
    }
}

pub(super) const TIMER: usize = 0x4e54;
const COLLAPSED: usize = 2;
pub(super) const MAX_ROWS: usize = 5;
pub(super) const ROW_HEIGHT: i32 = 52;
pub(super) const FOOTER: i32 = 32;

#[derive(Default)]
struct Expansion {
    expanded: bool,
    progress: f32,
}

impl Expansion {
    fn step(&mut self, step: f32) -> bool {
        let old = self.progress;
        self.progress = if self.expanded {
            (old + step).min(1.0)
        } else {
            (old - step).max(0.0)
        };
        old != self.progress
    }

    fn rows(&self, count: usize, capacity: usize) -> f32 {
        let base = COLLAPSED.min(capacity);
        let extra = count.min(capacity).saturating_sub(base);
        let p = self.progress;
        base as f32 + extra as f32 * p * p * (3.0 - 2.0 * p)
    }
}

fn capacity(hwnd: HWND) -> usize {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    let mut rect = RECT::default();
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the calendar exists across opens and both output buffers are local.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if GetWindowRect(hwnd, &mut rect).is_err() || !GetMonitorInfoW(monitor, &mut info).as_bool()
        {
            return MAX_ROWS;
        }
        let dpi = GetDpiForWindow(hwnd).max(96);
        let space =
            info.rcWork.bottom - rect.top - scaled(calendar::FIXED_HEIGHT + FOOTER + 6, dpi);
        (space / scaled(ROW_HEIGHT, dpi)).clamp(1, MAX_ROWS as i32) as usize
    }
}

#[derive(PartialEq)]
struct Item {
    id: u32,
    app_id: String,
    time: i64,
    app: String,
    summary: String,
}

fn item(n: UserNotification) -> Result<Item> {
    let app = n
        .AppInfo()
        .and_then(|a| a.DisplayInfo()?.DisplayName())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| "Notification".into());
    let binding = n.Notification()?.Visual()?.Bindings()?.GetAt(0)?;
    let summary = binding
        .GetTextElements()?
        .into_iter()
        .filter_map(|t| t.Text().ok())
        .map(|s| {
            s.to_string_lossy()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" — ");
    Ok(Item {
        id: n.Id()?,
        app_id: n
            .AppInfo()
            .and_then(|a| a.AppUserModelId())
            .map(|s| s.to_string_lossy())
            .unwrap_or_default(),
        time: n.CreationTime()?.UniversalTime,
        app,
        summary,
    })
}

// Some Windows hosts reject ClearNotifications even though the same
// listener can dismiss individual toasts. Keep going past stale IDs.
fn dismiss_ids(ids: Vec<u32>, mut remove: impl FnMut(u32) -> bool) -> HashSet<u32> {
    ids.into_iter().filter(|&id| remove(id)).collect()
}

fn clear_in_background(ids: Vec<u32>) -> std::io::Result<Receiver<HashSet<u32>>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("clear-notifications".into())
        .spawn(move || {
            // SAFETY: this new thread owns its COM apartment and listener.
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            if let Ok(listener) = Listener::Current() {
                let removed = dismiss_ids(ids, |id| listener.RemoveNotification(id).is_ok());
                // Closing the calendar drops this receiver. A reopened feed
                // will load current Windows state independently.
                let _ = tx.send(removed);
            }
            // SAFETY: the listener has dropped. Balance the successful initialization.
            unsafe { CoUninitialize() };
        })?;
    Ok(rx)
}

enum Pending {
    Clear(Receiver<HashSet<u32>>),
    Permission(IAsyncOperation<Access>),
    List(IAsyncOperation<IVectorView<UserNotification>>),
}

#[derive(Default)]
struct Feed {
    pending: Option<Pending>,
    refresh: Option<Instant>,
    items: Vec<Item>,
    scroll: scroll::Scroll,
    expansion: Expansion,
    capacity: usize,
    message: &'static str,
    can_request: bool,
    error: Option<&'static str>,
}

thread_local! {
    static GRANTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FEED: RefCell<Feed> = RefCell::new(Feed::default());
}

impl Feed {
    fn page(&self) -> usize {
        if self.expansion.expanded {
            self.capacity
        } else {
            COLLAPSED.min(self.capacity)
        }
        .max(1)
    }

    fn start(&mut self, request: bool) -> Result<()> {
        let listener = Listener::Current()?;
        self.refresh = None;
        // Some unpackaged Windows hosts return E_INVALIDARG here even
        // though RequestAccessAsync can provide a definitive answer.
        let access = match listener.GetAccessStatus() {
            Ok(status) => status,
            Err(e) if e.code() == windows::Win32::Foundation::E_INVALIDARG => {
                if GRANTED.get() {
                    Access::Allowed
                } else {
                    Access::Unspecified
                }
            }
            Err(e) => return Err(e),
        };
        self.apply_access(access, request)
    }

    fn apply_access(&mut self, access: Access, request: bool) -> Result<()> {
        self.can_request = false;
        GRANTED.set(access == Access::Allowed);
        match access {
            Access::Allowed => {
                self.pending = Some(Pending::List(
                    Listener::Current()?.GetNotificationsAsync(NotificationKinds::Toast)?,
                ));
            }
            Access::Unspecified if request => {
                self.message = "Waiting for Windows…";
                self.pending = Some(Pending::Permission(
                    Listener::Current()?.RequestAccessAsync()?,
                ));
            }
            Access::Unspecified => {
                self.items.clear();
                self.clamp_view();
                self.can_request = true;
                self.message = "Allow notification access";
            }
            _ => {
                self.items.clear();
                self.clamp_view();
                self.message = "Notification access denied";
            }
        }
        Ok(())
    }

    fn clamp_view(&mut self) {
        if self.items.len() <= COLLAPSED {
            self.expansion = Expansion::default();
        }
        let max = self.items.len().saturating_sub(self.page()) as f32;
        self.scroll.offset = self.scroll.offset.min(max);
    }

    fn replace_items(&mut self, mut items: Vec<Item>, count: u32) -> bool {
        items.sort_by_key(|i| std::cmp::Reverse(i.time));
        self.pending = None;
        self.refresh = Some(Instant::now() + Duration::from_secs(2));

        // Preserve the first visible item when new notifications arrive
        // above a reader. At the top, always show the newest arrival.
        if self.scroll.offset > 0.0 {
            if let Some(first) = self.items.get(self.scroll.offset as usize) {
                if let Some(index) = items.iter().position(|n| n.id == first.id) {
                    self.scroll.offset = index as f32 + self.scroll.offset.fract();
                }
            }
        }
        let message = if count == 0 {
            "No new notifications"
        } else {
            "Unable to display notifications"
        };
        let changed = self.items != items || self.message != message;
        if changed {
            self.error = None;
        }
        self.message = message;
        self.items = items;
        self.clamp_view();
        changed
    }

    // Poll only while open. GetResults never waits on the UI thread.
    fn advance(&mut self) -> Result<bool> {
        match &self.pending {
            Some(Pending::Clear(rx)) => {
                let removed = match rx.try_recv() {
                    Ok(ids) => ids,
                    Err(TryRecvError::Empty) => return Ok(false),
                    Err(TryRecvError::Disconnected) => HashSet::new(),
                };
                self.removed(|id| removed.contains(&id));
                if !self.items.is_empty() {
                    self.error = Some("Couldn't clear all notifications");
                }
                Ok(true)
            }
            Some(Pending::Permission(op)) => {
                if op.Status()? == AsyncStatus::Started {
                    return Ok(false);
                }
                let access = op.GetResults()?;
                self.pending = None;
                self.apply_access(access, false)?;
                Ok(true)
            }
            Some(Pending::List(op)) => {
                if op.Status()? == AsyncStatus::Started {
                    return Ok(false);
                }
                let list = op.GetResults()?;
                let count = list.Size()?;
                let items: Vec<_> = list.into_iter().filter_map(|n| item(n).ok()).collect();
                Ok(self.replace_items(items, count))
            }
            None if self.refresh.is_some_and(|t| Instant::now() >= t) => {
                self.start(false)?;
                Ok(self.pending.is_none())
            }
            None => Ok(false),
        }
    }
}

pub(super) fn open(hwnd: HWND, request: bool) {
    let capacity = capacity(hwnd);
    FEED.with(|f| {
        f.replace(Feed {
            capacity,
            message: "Loading notifications…",
            ..Default::default()
        })
    });
    update(hwnd, |feed| {
        feed.start(request)?;
        Ok(true)
    });
}

pub(super) fn close(hwnd: HWND) {
    release_drag(hwnd);
    // SAFETY: this window owns the listener poll timer.
    unsafe {
        let _ = KillTimer(hwnd, TIMER);
    }
    FEED.with(|f| f.replace(Feed::default()));
}

pub(super) fn tick(hwnd: HWND) {
    update(hwnd, Feed::advance);
}

fn update(hwnd: HWND, action: impl FnOnce(&mut Feed) -> Result<bool>) {
    let mut feed = FEED.with(|f| f.take());
    let changed = action(&mut feed).unwrap_or_else(|_| {
        feed = Feed {
            message: "Notifications unavailable",
            ..Default::default()
        };
        true
    });
    if !STATE.with(|s| s.borrow().as_ref().is_some_and(|st| st.calendar_open)) {
        return;
    }
    // SAFETY: the calendar owns this timer throughout its open lifetime.
    unsafe {
        if feed.pending.is_some() {
            SetTimer(hwnd, TIMER, 150, None);
        } else if feed.refresh.is_some() {
            SetTimer(hwnd, TIMER, 2000, None);
        } else {
            let _ = KillTimer(hwnd, TIMER);
        }
        FEED.with(|f| f.replace(feed));
        if changed {
            calendar::content_changed(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Target {
    Prev,
    Next,
    Access,
    Row(u32),
    Dismiss(u32),
    Clear,
    Expand,
    Scrollbar,
}

pub(super) fn heights(dpi: u32) -> (i32, i32) {
    FEED.with(|f| {
        let f = f.borrow();
        let capacity = f.capacity.max(1);
        let rows = f.expansion.rows(f.items.len(), capacity);
        let footer = if f.items.len().min(capacity) > COLLAPSED {
            scaled(FOOTER, dpi)
        } else {
            0
        };
        (
            (rows * scaled(ROW_HEIGHT, dpi) as f32).round() as i32,
            footer,
        )
    })
}

pub(super) fn frame() -> bool {
    use super::design::motion;
    let ms = motion::effective_ms(180);
    let step = motion::FRAME_INTERVAL_MS as f32 / ms.max(1) as f32;
    FEED.with(|f| f.borrow_mut().expansion.step(step))
}

fn access_rect(l: &CalLayout) -> RECT {
    RECT {
        bottom: l.notif_body.top + scaled(ROW_HEIGHT, l.dpi),
        ..l.notif_body
    }
}

fn clear_rect(l: &CalLayout) -> RECT {
    RECT {
        left: l.notif_header.right - scaled(70, l.dpi),
        ..l.notif_header
    }
}

fn dismiss_rect(row: RECT, dpi: u32) -> RECT {
    let side = scaled(26, dpi);
    let top = (row.top + row.bottom - side) / 2;
    RECT {
        left: row.right - side,
        top,
        right: row.right,
        bottom: top + side,
    }
}

pub(super) fn hit(l: &CalLayout, x: i32, y: i32) -> Option<Target> {
    FEED.with(|f| {
        let f = f.borrow();
        if f.clearing() {
            return None;
        }
        if !f.items.is_empty() && calendar::contains(clear_rect(l), x, y) {
            return Some(Target::Clear);
        }
        if calendar::contains(l.footer, x, y) {
            return Some(Target::Expand);
        }
        if f.track(l)
            .is_some_and(|t| calendar::contains(t.bounds, x, y))
        {
            return Some(Target::Scrollbar);
        }
        if !calendar::contains(l.notif_body, x, y) {
            return None;
        }
        if f.can_request && calendar::contains(access_rect(l), x, y) {
            return Some(Target::Access);
        }
        let target = f.visible(l).find_map(|(row, n)| {
            if calendar::contains(dismiss_rect(row, l.dpi), x, y) {
                Some(Target::Dismiss(n.id))
            } else {
                calendar::contains(row, x, y).then_some(Target::Row(n.id))
            }
        });
        target
    })
}

pub(super) fn tip(target: Option<Target>) -> String {
    match target {
        Some(Target::Clear) => "Clear all listed notifications".into(),
        Some(Target::Dismiss(_)) => "Dismiss notification".into(),
        Some(Target::Row(id)) => FEED.with(|f| {
            f.borrow()
                .items
                .iter()
                .find(|n| n.id == id)
                .map(|n| format!("Open {}\n{}", n.app, n.summary))
                .unwrap_or_default()
        }),
        _ => String::new(),
    }
}

impl Feed {
    fn clearing(&self) -> bool {
        matches!(self.pending, Some(Pending::Clear(_)))
    }

    fn clear(&mut self, start: impl FnOnce(Vec<u32>) -> std::io::Result<Receiver<HashSet<u32>>>) {
        if self.clearing() || self.items.is_empty() {
            return;
        }
        // Freeze the whole list at click time, including scrolled-out rows.
        // Replacing a pending list prevents stale rows from reappearing.
        match start(self.items.iter().map(|n| n.id).collect()) {
            Ok(rx) => {
                self.pending = Some(Pending::Clear(rx));
                self.error = None;
            }
            Err(_) => self.error = Some("Couldn't clear notifications"),
        }
    }

    fn removed(&mut self, dismissed: impl Fn(u32) -> bool) {
        // Discard any snapshot requested before Windows accepted the action.
        self.pending = None;
        self.items.retain(|n| !dismissed(n.id));
        self.clamp_view();
        self.refresh = Some(Instant::now() + Duration::from_secs(2));
        if self.items.is_empty() {
            self.message = "No new notifications";
        }
        self.error = None;
    }
}

pub(super) fn click(hwnd: HWND, target: Target) {
    match target {
        Target::Access => open(hwnd, true),
        Target::Expand => {
            FEED.with(|f| {
                let mut f = f.borrow_mut();
                f.expansion.expanded = !f.expansion.expanded;
                f.scroll.offset = 0.0;
            });
            calendar::animate(hwnd);
        }
        Target::Row(id) => {
            // Listener exposes the sender, not the original toast's action.
            // Never interpret notification text as a command or URL.
            let app = FEED.with(|f| {
                f.borrow()
                    .items
                    .iter()
                    .find(|n| n.id == id)
                    .map(|n| n.app_id.clone())
            });
            let Some(app) = app else { return };
            let path = format!(r"shell:AppsFolder\{app}");
            if !app.is_empty()
                && super::pending_launch::open(
                    std::path::Path::new(&path),
                    None,
                    false,
                    super::pending_launch::cursor_target(),
                )
            {
                calendar::hide_calendar(false);
            } else {
                FEED.with(|f| f.borrow_mut().error = Some("Can't open app"));
                // SAFETY: hwnd belongs to this calendar message.
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
        Target::Clear => update(hwnd, |feed| {
            feed.clear(clear_in_background);
            Ok(true)
        }),
        Target::Dismiss(id) => update(hwnd, |feed| {
            if feed.clearing() || !feed.items.iter().any(|n| n.id == id) {
                return Ok(false);
            }
            if Listener::Current()
                .and_then(|l| l.RemoveNotification(id))
                .is_ok()
            {
                feed.removed(|n| n == id);
            } else {
                feed.error = Some("Couldn't dismiss notification");
            }
            Ok(true)
        }),
        _ => {}
    }
}

fn layout(hwnd: HWND) -> CalLayout {
    // SAFETY: the calendar is live while its input message is handled.
    calendar::cal_layout(unsafe { GetDpiForWindow(hwnd) }.max(96))
}

fn repaint(hwnd: HWND) {
    // SAFETY: invalidates the calendar client area without erasing it.
    unsafe {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

pub(super) fn scroll(hwnd: HWND, delta: i16, x: i32, y: i32) {
    let mut pt = windows::Win32::Foundation::POINT { x, y };
    // SAFETY: WM_MOUSEWHEEL supplies signed screen coordinates.
    if !unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt) }.as_bool() {
        return;
    }
    let l = layout(hwnd);
    let area = RECT {
        top: l.notif_header.top,
        ..l.card
    };
    if calendar::contains(area, pt.x, pt.y) && FEED.with(|f| f.borrow_mut().wheel(delta)) {
        // Scrolling must not restart the listener poll or interrupt its pending request.
        calendar::refresh_hover(hwnd);
        calendar::animate(hwnd);
        repaint(hwnd);
    }
}

pub(super) fn begin_drag(hwnd: HWND, y: i32) {
    let l = layout(hwnd);
    if FEED.with(|f| f.borrow_mut().begin_drag(&l, y)) {
        // SAFETY: capture is scoped to this drag, released on button up or close.
        unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
        }
        repaint(hwnd);
    }
}

pub(super) fn drag(hwnd: HWND, y: i32) -> bool {
    let l = layout(hwnd);
    if FEED.with(|f| f.borrow_mut().drag(&l, y)) {
        repaint(hwnd);
        return true;
    }
    false
}

pub(super) fn cancel_drag() {
    FEED.with(|f| f.borrow_mut().end_drag());
}

pub(super) fn release_drag(hwnd: HWND) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
    if !FEED.with(|f| f.borrow_mut().end_drag()) {
        return false;
    }
    // SAFETY: never release another control's capture.
    unsafe {
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
    true
}

pub(super) fn paint(c: &mut dyn Canvas, l: &CalLayout) {
    let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
    FEED.with(|f| {
        let f = f.borrow();
        let count = f.items.len();
        let title = if count > 0 {
            format!("Notifications ({count})")
        } else {
            "Notifications".into()
        };
        c.set_text_color(COLORREF(color::text()));
        c.set_font_size(typography::CAPTION_PX);
        let clear = clear_rect(l);
        c.text(
            RECT {
                right: clear.left,
                ..l.notif_header
            },
            f.error.unwrap_or(&title),
            flags,
        );
        if f.clearing() {
            c.text(clear, "Clearing…", DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        } else if count > 0 {
            calendar::highlight(c, clear, l.dpi, Target::Clear);
            c.text(clear, "Clear all", DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        let body = l.notif_body;
        let h = scaled(ROW_HEIGHT, l.dpi);
        c.push_clip(body);
        if count == 0 {
            if f.can_request {
                calendar::highlight(c, access_rect(l), l.dpi, Target::Access);
            }
            c.set_text_color(COLORREF(if f.can_request {
                color::action_text()
            } else {
                color::text_muted()
            }));
            c.set_font_size(typography::BODY_PX);
            c.text(
                RECT {
                    bottom: body.top + h,
                    ..body
                },
                f.message,
                flags,
            );
        }
        for (row, n) in f.visible(l) {
            calendar::highlight(c, row, l.dpi, Target::Row(n.id));
            let top = row.top;
            let dismiss = dismiss_rect(row, l.dpi);
            calendar::highlight(c, dismiss, l.dpi, Target::Dismiss(n.id));
            c.set_text_color(COLORREF(color::text()));
            c.set_font_size(16);
            c.text(dismiss, "\u{00d7}", DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            let body = RECT {
                left: body.left + scaled(6, l.dpi),
                right: dismiss.left,
                ..body
            };
            c.set_font_size(typography::CAPTION_PX);
            c.set_text_color(COLORREF(color::text_muted()));
            c.text(
                RECT {
                    top,
                    bottom: top + h / 2,
                    ..body
                },
                &n.app,
                flags,
            );
            c.set_font_size(typography::BODY_PX);
            c.set_text_color(COLORREF(color::text()));
            c.text(
                RECT {
                    top: top + h / 2,
                    bottom: top + h,
                    ..body
                },
                &n.summary,
                flags,
            );
        }
        c.pop_clip();
        if let Some(track) = f.track(l) {
            track.paint(c, l.dpi);
        }
        if l.footer.bottom > l.footer.top {
            calendar::highlight(c, l.footer, l.dpi, Target::Expand);
            let mid = (l.footer.top + l.footer.bottom) / 2;
            let arrow = if f.expansion.progress >= 0.5 {
                super::glyph::CHEVRON_UP
            } else {
                super::glyph::CHEVRON_DOWN
            };
            let half =
                ((f.expansion.progress - 0.5).abs() * scaled(14, l.dpi) as f32).round() as i32;
            c.set_text_color(COLORREF(color::text()));
            c.set_font_size(typography::CAPTION_PX);
            let label = if f.expansion.expanded {
                "Show less"
            } else {
                "Show more"
            };
            let center = (l.footer.left + l.footer.right) / 2;
            let label_rect = RECT {
                right: l.footer.right - scaled(22, l.dpi),
                ..l.footer
            };
            c.text(label_rect, label, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
            let left = center + scaled(28, l.dpi);
            if half > 0 {
                c.glyph(
                    RECT {
                        left,
                        right: left + scaled(16, l.dpi),
                        top: mid - half,
                        bottom: mid + half,
                    },
                    arrow,
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feed_orders_newest_first_and_clamps_when_notifications_disappear() {
        let mut feed = Feed {
            capacity: MAX_ROWS,
            ..Default::default()
        };
        let row = |time| Item {
            id: time as u32,
            app_id: String::new(),
            time,
            app: String::new(),
            summary: String::new(),
        };
        feed.replace_items(vec![row(2), row(1), row(3)], 3);
        assert_eq!(feed.items[0].time, 3);
        feed.scroll.offset = 1.0;
        feed.replace_items(vec![row(1)], 1);
        assert_eq!(feed.scroll.offset, 0.0);
        feed.replace_items(vec![], 0);
        assert_eq!(feed.message, "No new notifications");
        feed.replace_items(vec![], 1);
        assert_eq!(feed.message, "Unable to display notifications");
    }

    #[test]
    fn permission_prompt_is_explicit_and_denial_clears_content() {
        let mut feed = Feed::default();
        feed.apply_access(Access::Unspecified, false).unwrap();
        assert!(feed.can_request && feed.pending.is_none());
        feed.items.push(Item {
            id: 1,
            app_id: String::new(),
            time: 0,
            app: String::new(),
            summary: String::new(),
        });
        feed.apply_access(Access::Denied, false).unwrap();
        assert!(!feed.can_request && feed.items.is_empty());
    }

    #[test]
    fn dismissal_uses_windows_id_and_does_not_remove_similar_rows() {
        let mut feed = Feed::default();
        for id in [42, 17] {
            feed.items.push(Item {
                id,
                app_id: "app".into(),
                app: "App".into(),
                time: 1,
                summary: "Hello".into(),
            });
        }
        feed.removed(|id| id == 17);
        assert_eq!(feed.items.len(), 1);
        assert_eq!(feed.items[0].id, 42);
        assert!(feed.error.is_none());
    }

    #[test]
    fn clear_all_continues_after_failure_and_retries_only_remaining_rows() {
        let mut feed = populated(12);
        feed.scroll.offset = 3.0;
        feed.expansion.expanded = true;
        let (tx, rx) = mpsc::channel();
        let mut calls = Vec::new();
        feed.clear(|ids| {
            let removed = dismiss_ids(ids, |id| {
                calls.push(id);
                id != 9
            });
            tx.send(removed).unwrap();
            Ok(rx)
        });
        feed.clear(|_| panic!("duplicate batch"));
        assert!(feed.advance().unwrap());
        assert_eq!(calls, (1..=12).rev().collect::<Vec<_>>());
        assert_eq!(feed.items.len(), 1);
        assert_eq!(feed.items[0].id, 9);
        assert!(feed.error.is_some());
        assert_eq!(feed.scroll.offset, 0.0);
        assert!(!feed.expansion.expanded);
        assert!(feed.refresh.is_some());
        feed.clear(|ids| {
            assert_eq!(ids, [9]);
            let (tx, rx) = mpsc::channel();
            tx.send(dismiss_ids(ids, |_| true)).unwrap();
            Ok(rx)
        });
        assert!(feed.advance().unwrap());
        assert!(feed.error.is_none());
        assert!(feed.items.is_empty());
        assert_eq!(feed.message, "No new notifications");
    }

    #[test]
    fn clear_targets_only_the_snapshot_at_click_time() {
        let mut feed = populated(3);
        let (tx, rx) = mpsc::channel();
        let mut windows = HashSet::from([1, 2, 3]);
        feed.clear(|ids| {
            windows.remove(&2); // Dismissed elsewhere before the worker runs.
            windows.insert(4); // A new toast arrived.
            tx.send(dismiss_ids(ids, |id| windows.remove(&id))).unwrap();
            Ok(rx)
        });
        assert!(feed.advance().unwrap());
        assert_eq!(windows, HashSet::from([4]));
        assert!(feed.replace_items(windows.into_iter().map(sample).collect(), 1));
        assert_eq!(feed.items[0].id, 4);
        assert!(feed.error.is_none());
    }

    #[test]
    fn failed_clear_worker_leaves_rows_available_for_retry() {
        let mut feed = populated(3);
        let (tx, rx) = mpsc::channel();
        feed.clear(|_| Ok(rx));
        assert!(!feed.advance().unwrap());
        drop(tx);
        assert!(feed.advance().unwrap());
        assert!(!feed.clearing());
        assert!(feed.error.is_some());
        assert_eq!(feed.items.len(), 3);
    }

    #[test]
    fn expansion_is_reversible_and_never_extends_past_content_or_monitor() {
        let mut e = Expansion::default();
        assert_eq!(e.rows(8, 5), 2.0);
        e.expanded = true;
        assert!(e.step(0.5));
        assert_eq!(e.rows(8, 5), 3.5);
        e.expanded = false;
        assert!(e.step(0.25));
        assert!(e.rows(8, 5) < 3.5);
        e.expanded = true;
        assert!(e.step(1.0));
        assert!(!e.step(1.0));
        assert_eq!(e.rows(3, 5), 3.0);
        assert_eq!(e.rows(30, 4), 4.0);
        assert_eq!(e.rows(30, 1), 1.0);
    }

    fn sample(id: u32) -> Item {
        Item {
            id,
            time: id as i64,
            app_id: "example".into(),
            app: "Calendar".into(),
            summary: format!("Design review starts in {id} minutes"),
        }
    }

    fn populated(count: u32) -> Feed {
        let mut f = Feed {
            capacity: MAX_ROWS,
            ..Default::default()
        };
        f.replace_items((1..=count).map(sample).collect(), count);
        f
    }

    #[test]
    fn small_deltas_accumulate_and_refresh_keeps_the_same_row_in_view() {
        let mut f = populated(9);
        assert!(!f.wheel(120));
        assert!(f.wheel(-120));
        assert!(f.expansion.expanded);
        assert_eq!(f.scroll.offset, 0.0);
        for _ in 0..4 {
            assert!(f.wheel(-15));
        }
        assert_eq!(f.scroll.offset, 0.5);
        assert!(f.wheel(-120));
        f.replace_items((1..=10).map(sample).collect(), 10);
        assert_eq!(f.scroll.offset, 2.5);
        f.wheel(i16::MIN);
        assert_eq!(f.scroll.offset, 5.0);
        f.wheel(i16::MAX);
        assert_eq!(f.scroll.offset, 0.0);
        f.replace_items((1..=11).map(sample).collect(), 11);
        assert_eq!(f.scroll.offset, 0.0);
    }

    #[test]
    fn clipped_rows_actions_and_thumb_use_the_same_geometry() {
        for dpi in [96, 120, 144, 192, 240] {
            let mut f = populated(9);
            f.wheel(-120);
            f.expansion.step(1.0);
            f.wheel(-60);
            FEED.with(|cell| cell.replace(f));
            let l = calendar::cal_layout(dpi);
            let b = l.notif_body;
            assert!(l.card.bottom <= scaled(calendar::CAL_HEIGHT, dpi));
            assert_eq!(hit(&l, b.left, b.top), Some(Target::Row(9)));
            assert_eq!(hit(&l, b.left, b.bottom - 1), Some(Target::Row(4)));
            assert_eq!(hit(&l, b.left, b.bottom), Some(Target::Expand));
            assert_eq!(hit(&l, b.right, b.top), Some(Target::Scrollbar));
            assert_eq!(
                hit(&l, b.right - scaled(20, dpi), b.top + scaled(52, dpi)),
                Some(Target::Dismiss(8))
            );
            assert_eq!(hit(&l, b.right - 1, b.top - 1), Some(Target::Clear));
            FEED.with(|cell| {
                let mut f = cell.take();
                assert!(f.begin_drag(&l, b.bottom - 1));
                assert_eq!(f.scroll.offset, 4.0);
                assert!(f.drag(&l, b.top - 100));
                assert_eq!(f.scroll.offset, 0.0);
                assert!(f.end_drag());
                assert!(!f.drag(&l, b.bottom));
            });
        }
    }

    #[test]
    fn short_lists_have_no_scrollbar_or_extra_footer() {
        for count in 0..=5 {
            let mut f = populated(count);
            f.wheel(-120);
            f.expansion.step(1.0);
            FEED.with(|cell| cell.replace(f));
            let l = calendar::cal_layout(96);
            assert_eq!(l.footer.bottom > l.footer.top, count > 2);
            FEED.with(|cell| assert!(cell.take().track(&l).is_none()));
        }
    }

    #[test]
    fn banner_follows_bar_on_offset_monitor() {
        let bar = RECT {
            left: -1920,
            right: 0,
            top: 100,
            bottom: 160,
        };
        assert_eq!(banner_origin(bar, 400, 12), Some((-1160, 172)));
        assert_eq!(banner_origin(bar, 0, 12), None);
        assert_eq!(banner_origin(bar, 2000, 12), None);
    }
}
