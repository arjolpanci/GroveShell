//! Native toast positioning and a read-only, calendar-scoped Windows feed.
use std::cell::RefCell;
use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Foundation::{AsyncStatus, Collections::IVectorView, IAsyncOperation};
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    InvalidateRect, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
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
const PAGE: usize = 2;

#[derive(PartialEq)]
struct Item {
    id: u32,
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
        time: n.CreationTime()?.UniversalTime,
        app,
        summary,
    })
}

enum Pending {
    Permission(IAsyncOperation<Access>),
    List(IAsyncOperation<IVectorView<UserNotification>>),
}

#[derive(Default)]
struct Feed {
    pending: Option<Pending>,
    refresh: Option<Instant>,
    items: Vec<Item>,
    offset: usize,
    message: &'static str,
    can_request: bool,
}

thread_local! {
    static GRANTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FEED: RefCell<Feed> = RefCell::new(Feed::default());
}

impl Feed {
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
                self.can_request = true;
                self.message = "Allow notification access";
            }
            _ => {
                self.items.clear();
                self.message = "Access denied · Use Win+N";
            }
        }
        Ok(())
    }

    fn replace_items(&mut self, mut items: Vec<Item>, count: u32) -> bool {
        items.sort_by_key(|i| std::cmp::Reverse(i.time));
        self.pending = None;
        self.refresh = Some(Instant::now() + Duration::from_secs(2));
        self.offset = self.offset.min(items.len().saturating_sub(PAGE));
        let message = if count == 0 {
            "No new notifications"
        } else {
            "Open Win+N for all notifications"
        };
        let changed = self.items != items || self.message != message;
        self.message = message;
        self.items = items;
        changed
    }

    // Poll only while open. GetResults never waits on the UI thread.
    fn advance(&mut self) -> Result<bool> {
        match &self.pending {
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
    FEED.with(|f| {
        f.replace(Feed {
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
            message: "Notifications unavailable · Use Win+N",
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
}

fn row_rect(body: RECT, i: usize) -> RECT {
    let height = (body.bottom - body.top) / PAGE as i32;
    let top = body.top + i as i32 * height;
    RECT { top, bottom: top + height, ..body }
}

pub(super) fn hit(l: &CalLayout, x: i32, y: i32) -> Option<Target> {
    FEED.with(|f| {
        let f = f.borrow();
        if f.can_request && calendar::contains(row_rect(l.notif_body, 0), x, y) {
            return Some(Target::Access);
        }
        f.items.iter().skip(f.offset).take(PAGE).enumerate().find_map(|(i, n)| {
            calendar::contains(row_rect(l.notif_body, i), x, y).then_some(Target::Row(n.id))
        })
    })
}

pub(super) fn click(hwnd: HWND, target: Target) {
    if target == Target::Access {
        open(hwnd, true);
    }
}

pub(super) fn scroll(hwnd: HWND, delta: isize) {
    update(hwnd, |f| {
        let old = f.offset;
        f.offset = old
            .saturating_add_signed(delta)
            .min(f.items.len().saturating_sub(PAGE));
        Ok(old != f.offset)
    });
}

pub(super) fn paint(c: &mut dyn Canvas, l: &CalLayout) {
    let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
    FEED.with(|f| {
        let f = f.borrow();
        let count = f.items.len();
        let title = if count > PAGE {
            format!(
                "Notifications    {}–{} of {}   ·   Scroll",
                f.offset + 1,
                f.offset + PAGE,
                count
            )
        } else {
            "Notifications".into()
        };
        c.set_text_color(COLORREF(color::text()));
        c.set_font_size(typography::CAPTION_PX);
        c.text(l.notif_header, &title, flags);
        let body = l.notif_body;
        let h = (body.bottom - body.top) / PAGE as i32;
        if count == 0 {
            if f.can_request {
                calendar::highlight(c, row_rect(body, 0), l.dpi, Target::Access);
            }
            c.set_text_color(COLORREF(if f.can_request {
                color::accent()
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
        for (i, n) in f.items.iter().skip(f.offset).take(PAGE).enumerate() {
            let row = row_rect(body, i);
            calendar::highlight(c, row, l.dpi, Target::Row(n.id));
            let top = row.top;
            let body = RECT { left: body.left + scaled(6, l.dpi), ..body };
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
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feed_orders_newest_first_and_clamps_when_notifications_disappear() {
        let mut feed = Feed::default();
        let row = |time| Item {
            id: time as u32,
            time,
            app: String::new(),
            summary: String::new(),
        };
        feed.replace_items(vec![row(2), row(1), row(3)], 3);
        assert_eq!(feed.items[0].time, 3);
        feed.offset = 1;
        feed.replace_items(vec![row(1)], 1);
        assert_eq!(feed.offset, 0);
        feed.replace_items(vec![], 0);
        assert_eq!(feed.message, "No new notifications");
        feed.replace_items(vec![], 1);
        assert!(feed.message.contains("Win+N"));
    }

    #[test]
    fn permission_prompt_is_explicit_and_denial_clears_content() {
        let mut feed = Feed::default();
        feed.apply_access(Access::Unspecified, false).unwrap();
        assert!(feed.can_request && feed.pending.is_none());
        feed.items.push(Item {
            id: 1,
            time: 0,
            app: String::new(),
            summary: String::new(),
        });
        feed.apply_access(Access::Denied, false).unwrap();
        assert!(!feed.can_request && feed.items.is_empty());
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
