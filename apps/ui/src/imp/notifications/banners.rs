//! One nonactivating popup below the primary clock, shared by every sender.
use super::{banner_origin, open_sender, source, Item};
use crate::imp::{
    canvas::{Canvas, D2DCanvas, GdiCanvas},
    design::{color, metrics, motion, typography},
    flyout::{Flyout, FlyoutPhase},
    glass, gpu,
    state::{scaled, STATE},
};
use std::{cell::RefCell, collections::VecDeque, sync::mpsc, time::Instant};
use windows::core::w;
use windows::Win32::{
    Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::*,
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT},
        WindowsAndMessaging::*,
    },
};

pub(super) const UPDATE: u32 = WM_APP + 41;
const FRAME: usize = 1;
const EXPIRE: usize = 2;
const TIMEOUT: u32 = 6000;
const HEIGHT: i32 = 96;
const CLOSE: i32 = 36;
const LEAVE: u32 = 0x02a3;

struct Panel {
    hwnd: HWND,
    rx: mpsc::Receiver<source::Update>,
    queue: VecDeque<Group>,
    surface: Option<gpu::GpuSurface>,
    motion: Flyout,
    hover: Option<bool>,
    dpi: u32,
    width: i32,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

fn with<T>(f: impl FnOnce(&mut Panel) -> T) -> Option<T> {
    PANEL.with(|p| p.borrow_mut().as_mut().map(f))
}

pub(crate) fn start(instance: HINSTANCE) -> Option<source::Worker> {
    let class = w!("GroveShellClockBanner");
    // SAFETY: the class, instance and procedure live for the UI thread's
    // lifetime. Only start borrowing settings after creating our own HWND.
    let (hwnd, surface) = unsafe {
        crate::imp::register_class(instance, class, Some(proc), crate::imp::NULL_BRUSH_SENTINEL)
            .ok()?;
        let create = |extra| {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | extra,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                instance,
                None,
            )
            .ok()
        };
        let mut hwnd = create(if gpu::is_enabled() {
            WS_EX_NOREDIRECTIONBITMAP
        } else {
            WINDOW_EX_STYLE::default()
        })?;
        let surface = gpu::create_surface(hwnd, 380, HEIGHT);
        if gpu::is_enabled() && surface.is_none() {
            // GDI needs a redirection bitmap. Rebuild before borrowing settings.
            let _ = DestroyWindow(hwnd);
            hwnd = create(WINDOW_EX_STYLE::default())?;
        }
        (hwnd, surface)
    };
    crate::imp::disable_native_transitions(hwnd);
    crate::imp::apply_surface_material(hwnd, crate::imp::design::material::Surface::Flyout);
    let (tx, rx) = mpsc::sync_channel(8);
    PANEL.with(|p| {
        p.replace(Some(Panel {
            hwnd,
            rx,
            surface,
            queue: VecDeque::new(),
            motion: Flyout::new(),
            hover: None,
            dpi: 96,
            width: 0,
        }))
    });
    source::start(hwnd, tx)
}

pub(crate) fn clear() {
    source::watch(std::iter::empty());
    let Some(hwnd) = with(|p| {
        p.queue.clear();
        p.motion = Flyout::new();
        p.hover = None;
        p.hwnd
    }) else {
        return;
    };
    // SAFETY: no panel or app state borrow spans a visibility change.
    unsafe {
        let _ = KillTimer(hwnd, FRAME);
        let _ = KillTimer(hwnd, EXPIRE);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn anchor() -> Option<(RECT, u32)> {
    let bar = STATE.with(|s| {
        let st = s.try_borrow().ok()?;
        let st = st.as_ref()?;
        (!st.calendar_open && !st.quick_settings_open).then_some(st.primary_bar_hwnd)
    })?;
    let mut bounds = RECT::default();
    // SAFETY: local output storage, a stale bar simply fails the query.
    unsafe {
        GetWindowRect(bar, &mut bounds).ok()?;
        Some((bounds, GetDpiForWindow(bar).max(96)))
    }
}

// A broken popup must not keep native banners suppressed. The worker
// releases its session on the next poll and stays off until restart.
fn fail() {
    source::FAILED.store(true, std::sync::atomic::Ordering::Release);
    clear();
}

fn receive(hwnd: HWND) {
    if source::FAILED.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let Some(Some(update)) = with(|p| p.rx.try_recv().ok()) else {
        return;
    };
    if anchor().is_none() {
        clear();
        return;
    }
    let change = with(|p| {
        let change = reconcile(&mut p.queue, update);
        watch_queue(&p.queue);
        match change {
            Change::Arrival if p.motion.phase == FlyoutPhase::Closing => Change::Replace,
            // A busy sender must not keep restarting the timeout ahead of others.
            Change::Arrival if p.queue.len() > 1 => Change::Refresh,
            _ => change,
        }
    });
    match change {
        Some(Change::Replace) => begin(hwnd),
        Some(Change::Arrival) => frame(hwnd),
        Some(Change::Refresh) => {
            // SAFETY: repaint the existing popup without restarting its timers.
            unsafe { let _ = InvalidateRect(hwnd, None, false); }
        }
        _ => {}
    }
}

pub(super) struct Group {
    pub rows: Vec<Item>,
}

impl Group {
    fn sender(&self) -> &str {
        &self.rows[0].app_id
    }

    fn preview(&self) -> Item {
        let mut latest = self.rows.last().unwrap().clone();
        if self.rows.len() > 1 {
            latest.app = format!("{} notifications · {} · View history", self.rows.len(), latest.app);
        }
        latest
    }
}

fn watch_queue(queue: &VecDeque<Group>) {
    source::watch(queue.iter().flat_map(|g| g.rows.iter().map(|n| n.id)));
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Unchanged,
    Replace,
    Arrival,
    Refresh,
}

pub(super) fn reconcile(queue: &mut VecDeque<Group>, update: source::Update) -> Change {
    let old = queue.front().map(Group::preview);
    queue.retain_mut(|g| {
        g.rows.retain(|n| update.live.contains(&n.id));
        !g.rows.is_empty()
    });
    // Edits never resurrect a banner dismissed or expired during the poll.
    for row in update.revised {
        if let Some(existing) = queue.iter_mut().flat_map(|g| &mut g.rows)
            .find(|n| n.id == row.id && n.app_id == row.app_id)
        {
            *existing = row;
        }
    }
    let mut arrival = false;
    for row in update.fresh {
        arrival |= old.as_ref().is_some_and(|n| n.app_id == row.app_id);
        if let Some(group) = queue.iter_mut().find(|g| g.sender() == row.app_id) {
            group.rows.push(row);
        } else {
            queue.push_back(Group { rows: vec![row] });
        }
    }
    let new = queue.front().map(Group::preview);
    if old.as_ref().map(|n| &n.app_id) != new.as_ref().map(|n| &n.app_id) {
        Change::Replace
    } else if arrival {
        Change::Arrival
    } else if old != new {
        Change::Refresh
    } else {
        Change::Unchanged
    }
}

fn advance(p: &mut Panel) {
    p.queue.pop_front();
    watch_queue(&p.queue);
}

fn begin(hwnd: HWND) {
    let show = with(|p| {
        p.hover = None;
        p.motion.open();
        !p.queue.is_empty()
    });
    if show != Some(true) {
        clear();
        return;
    }
    // SAFETY: both timers belong to this window.
    unsafe {
        let _ = KillTimer(hwnd, EXPIRE);
        let _ = KillTimer(hwnd, FRAME);
    }
    frame(hwnd);
}

fn expire(hwnd: HWND) {
    // SAFETY: this is the current banner's timer.
    unsafe {
        let _ = KillTimer(hwnd, EXPIRE);
    }
    if with(|p| p.hover.is_none() && p.motion.phase == FlyoutPhase::Open) == Some(true) {
        with(|p| p.motion.close());
        frame(hwnd);
    }
}

fn frame(hwnd: HWND) {
    let Some((bar, dpi)) = anchor() else {
        clear();
        return;
    };
    let width = scaled(380, dpi).min(bar.right - bar.left - scaled(16, dpi));
    let Some((x, y)) = banner_origin(bar, width, scaled(8, dpi)) else {
        clear();
        return;
    };
    let Some((phase, height, hovered)) = with(|p| {
        p.dpi = dpi;
        p.width = width;
        let progress = p.motion.tick(Instant::now());
        (
            p.motion.phase,
            p.motion.reveal_extent(progress, scaled(HEIGHT, dpi)),
            p.hover.is_some(),
        )
    }) else {
        return;
    };
    if phase == FlyoutPhase::Hidden {
        with(advance);
        begin(hwnd);
        return;
    }
    // SAFETY: all state borrows ended. The popup never takes foreground
    // or capture. Its bounds clip the portion still behind the clock.
    unsafe {
        if SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height.max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
        .is_err()
        {
            fail();
            return;
        }
        let _ = InvalidateRect(hwnd, None, false);
        if phase == FlyoutPhase::Open {
            let _ = KillTimer(hwnd, FRAME);
            if !hovered && SetTimer(hwnd, EXPIRE, TIMEOUT, None) == 0 {
                fail();
            }
        } else if SetTimer(hwnd, FRAME, motion::FRAME_INTERVAL_MS, None) == 0 {
            fail();
        }
    }
}

struct View {
    row: Item,
    width: i32,
    dpi: u32,
    hover: Option<bool>,
}

fn draw(c: &mut impl Canvas, p: &View, height: i32) {
    let row = &p.row;
    let s = |n| scaled(n, p.dpi);
    let top = height - s(HEIGHT);
    let card = RECT {
        left: 0,
        top,
        right: p.width,
        bottom: height,
    };
    let radius = if c.supports_alpha() {
        s(metrics::RADIUS_CARD)
    } else {
        0
    };
    glass::paint(c, card, radius, glass::Panel::Calendar);
    let close = RECT {
        left: p.width - s(CLOSE),
        right: p.width,
        ..card
    };
    if p.hover == Some(true) {
        c.fill_round_rect(
            RECT {
                top: top + s(32),
                bottom: height - s(32),
                right: p.width - s(4),
                ..close
            },
            s(metrics::RADIUS_CHIP),
            COLORREF(color::surface_overlay()),
        );
    }
    c.set_text_color(COLORREF(color::text()));
    c.set_font_size(typography::SUBTITLE_PX);
    c.text(close, "\u{00D7}", DT_CENTER | DT_SINGLELINE | DT_VCENTER);
    let line = RECT {
        left: s(16),
        top: top + s(10),
        bottom: top + s(34),
        right: close.left,
    };
    let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
    c.set_font_size(typography::CAPTION_PX);
    c.set_text_color(COLORREF(color::text_muted()));
    c.text(line, &row.app, flags);
    c.set_text_color(COLORREF(color::text()));
    c.set_font_size(typography::BODY_PX);
    let (title, body) = row
        .summary
        .split_once(" \u{2014} ")
        .unwrap_or((&row.summary, ""));
    c.text(
        RECT {
            top: line.bottom,
            bottom: top + s(58),
            ..line
        },
        title,
        flags,
    );
    if !body.is_empty() {
        c.set_text_color(COLORREF(color::text_muted()));
        c.text(
            RECT {
                top: top + s(58),
                bottom: height - s(10),
                ..line
            },
            body,
            flags,
        );
    }
}

fn paint(hwnd: HWND) {
    // SAFETY: paired paint calls on this window. The back buffer belongs
    // to this paint pass and is deselected before it is deleted.
    unsafe {
        let mut painted = true;
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut r = RECT::default();
        let content = with(|p| {
            let view = View {
                row: p.queue.front()?.preview(),
                width: p.width,
                dpi: p.dpi,
                hover: p.hover,
            };
            Some((view, p.surface.take()))
        })
        .flatten();
        if let Some((view, mut surface)) = content {
            painted = false;
            let _ = GetClientRect(hwnd, &mut r);
            if let Some(ref mut layer) = surface {
                if layer.ensure_capacity(view.width, scaled(HEIGHT, view.dpi)) {
                    gpu::redraw(layer, |ctx| {
                        painted = true;
                        gpu::clear_transparent(ctx);
                        draw(&mut D2DCanvas::new(ctx, view.dpi), &view, r.bottom);
                    });
                }
                with(|p| p.surface = surface);
            } else if r.right > 0 && r.bottom > 0 {
                let mem = CreateCompatibleDC(dc);
                let bitmap = CreateCompatibleBitmap(dc, r.right, r.bottom);
                let old = SelectObject(mem, bitmap);
                if !old.is_invalid() {
                    draw(&mut GdiCanvas::new(mem, view.dpi), &view, r.bottom);
                    painted = BitBlt(dc, 0, 0, r.right, r.bottom, mem, 0, 0, SRCCOPY).is_ok();
                    SelectObject(mem, old);
                }
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem);
            }
        }
        let _ = EndPaint(hwnd, &ps);
        if !painted {
            fail();
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let x = lp.0 as i16 as i32;
    match msg {
        UPDATE => receive(hwnd),
        WM_PAINT => paint(hwnd),
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wp.0 == FRAME => {
            if with(|p| p.motion.is_animating()) == Some(true) {
                frame(hwnd);
            }
        }
        WM_TIMER if wp.0 == EXPIRE => expire(hwnd),
        WM_MOUSEMOVE => {
            let changed = with(|p| {
                let close = x >= p.width - scaled(CLOSE, p.dpi);
                p.hover.replace(close) != Some(close)
            });
            if changed == Some(true) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                };
                if TrackMouseEvent(&mut track).is_ok() {
                    let _ = KillTimer(hwnd, EXPIRE);
                } else {
                    with(|p| p.hover = None);
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        LEAVE => {
            if with(|p| {
                p.hover = None;
                p.motion.phase == FlyoutPhase::Open
            }) == Some(true)
            {
                if SetTimer(hwnd, EXPIRE, TIMEOUT, None) == 0 {
                    fail();
                }
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
        WM_LBUTTONUP => {
            let app = with(|p| {
                let group = p.queue.front()?;
                (x < p.width - scaled(CLOSE, p.dpi)).then(|| (group.sender().to_owned(), group.rows.len()))
            })
            .flatten();
            if matches!(app, Some((_, 2..))) {
                clear();
                let anchor = STATE.with(|s| {
                    let state = s.borrow();
                    let st = state.as_ref()?;
                    (!st.calendar_open).then(|| (st.primary_bar_hwnd, st.primary_monitor.clone()))
                });
                if let Some((bar, monitor)) = anchor {
                    crate::imp::calendar::toggle_calendar(bar, &monitor);
                }
            } else {
                expire_click(hwnd);
                if let Some((app, _)) = app {
                    open_sender(&app);
                }
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

fn expire_click(hwnd: HWND) {
    with(advance);
    begin(hwnd);
}

#[test]
fn fallback_paints_message_and_confines_hover_to_close_button() {
    for dpi in [96, 144, 192] {
        let width = scaled(380, dpi);
        let height = scaled(HEIGHT, dpi);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: this test owns the memory DC and DIB. Copy the pixels
        // after flushing GDI, then deselect the bitmap before deleting it.
        let render = |summary: &str, hover| unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bitmap);
            let len = (width * height) as usize;
            std::ptr::write_bytes(bits.cast::<u32>(), 0, len);
            let view = View {
                width,
                dpi,
                hover,
                row: Item {
                    id: 1,
                    time: 0,
                    app_id: "test".into(),
                    app: "App".into(),
                    summary: summary.into(),
                },
            };
            draw(&mut GdiCanvas::new(dc, dpi), &view, height);
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), len).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(dc);
            pixels
        };

        let message = "Title \u{2014} Message";
        let idle = render(message, None);
        assert!(idle != render("Title", None));
        let hover = render(message, Some(true));
        assert!(idle != hover);
        for (i, (a, b)) in idle.iter().zip(hover).enumerate() {
            if *a != b {
                assert!(i as i32 % width >= width - scaled(CLOSE, dpi));
            }
        }
    }
}
