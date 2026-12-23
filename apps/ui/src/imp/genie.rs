//! The dock's minimize effect: windows pour into their dock icon (the
//! genie) or shrink into it (scale), and come back out of it when the
//! dock restores them.
//!
//! Windows plays its own minimize animation from inside DWM, where no
//! other process can reach it, and announces a minimize only once the
//! window is already iconic. So the system animation is switched off
//! while the effect is on (recorded first, see
//! `groveshell_common::min_animate`, and put back on quit, by the
//! watchdog after a crash, and by the recovery tool), and the shell
//! draws its own on a click-through overlay over the monitor, from the
//! last picture `last_seen` took of the window.
//!
//! Every minimize animates, whatever started it. On the dock's monitor
//! it goes into the app's icon; on another monitor it shrinks to the
//! bottom of that screen instead of flying across. Restores animate only
//! when the dock starts them, since only then can the window be held
//! back until the effect has played; a window restored from Alt+Tab or a
//! notification simply appears.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, D2D1_INTERPOLATION_MODE_LINEAR};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, IsIconic, KillTimer, RegisterClassW, SetTimer, SetWindowPos, ShowWindow, HTTRANSPARENT,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_MINIMIZE, WM_NCHITTEST, WM_TIMER, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

mod opening;
pub(super) use opening::animate_open;

use super::design::motion;
use super::gpu::{self, GpuSurface};

/// How long the effect takes at normal speed.
const DURATION_MS: u32 = 400;
/// Bands the picture is cut into for the genie: one per this many pixels
/// of window height, within the bounds below. Each band maps its slice
/// of the picture straight across while its sides slant, so few, tall
/// bands showed as steps down the curved sides.
const STRIP_PX: i32 = 6;
const MIN_STRIPS: usize = 48;
const MAX_STRIPS: usize = 200;

/// How many bands a window `height` pixels tall is cut into.
pub(crate) fn strips_for(height: i32) -> usize {
    ((height.max(0) / STRIP_PX) as usize).clamp(MIN_STRIPS, MAX_STRIPS)
}
/// Side of the square a window shrinks into away from the dock (96-DPI).
const AWAY_SIZE: i32 = 64;
/// The fallback frame source, when the display-paced clock is unavailable.
const FRAME_TIMER: usize = 1;
/// A frame from `frame_clock`.
const WM_GENIE_FRAME: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
/// How long a window coming back out of the dock stays covered by the
/// effect's last frame after it has been restored, so it has painted
/// itself by the time the overlay goes and nothing flickers through.
const RESTORE_LINGER_MS: u64 = 160;

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The genie at `t` (0 = the window, 1 = inside the icon), as the
/// `strips + 1` row edges of a picture cut into `strips` horizontal
/// bands, top to bottom: each row's y and its left and right ends.
///
/// The sides bend in toward the icon first, the way a cloth is drawn
/// into a lamp; then the picture slides down into it, the bottom
/// leading, so it pours rather than shrinks. Written for an icon below
/// the window, which is where the dock is.
pub(crate) fn genie_strips(from: RECT, to: RECT, t: f32, strips: usize) -> Vec<(f32, f32, f32)> {
    let (fl, ft, fr, fb) = (from.left as f32, from.top as f32, from.right as f32, from.bottom as f32);
    let (tl, tt, tr, tb) = (to.left as f32, to.top as f32, to.right as f32, to.bottom as f32);
    let bend = smoothstep(0.0, 0.48, t);
    let slide = smoothstep(0.18, 1.0, t);
    let reach = (tb - ft).max(1.0);
    (0..=strips)
        .map(|i| {
            let v = i as f32 / strips.max(1) as f32;
            // The bottom rows travel first: a lower power of the same
            // progress.
            let s = slide.powf(2.0 - v);
            let y = lerp(ft + v * (fb - ft), tt + v * (tb - tt), s);
            // How far down the path this row is sets how tightly it is
            // drawn in; by the end every row is the icon's width.
            let curve = ((y - ft) / reach).clamp(0.0, 1.0);
            let k = (bend * (curve * curve * (3.0 - 2.0 * curve))).max(s);
            (y, lerp(fl, tl, k), lerp(fr, tr, k))
        })
        .collect()
}

/// `from` moved and resized toward `to` by `t`.
pub(crate) fn scale_rect(from: RECT, to: RECT, t: f32) -> RECT {
    let at = |a: i32, b: i32| lerp(a as f32, b as f32, t).round() as i32;
    RECT {
        left: at(from.left, to.left),
        top: at(from.top, to.top),
        right: at(from.right, to.right),
        bottom: at(from.bottom, to.bottom),
    }
}

/// Where a window minimizing on `monitor` goes, and whether that is its
/// dock icon. Only a window on the dock's own monitor flies into its
/// icon; elsewhere it shrinks to a `size` square at the bottom centre of
/// its own screen rather than crossing to another one.
pub(crate) fn minimize_target(on_dock_monitor: bool, icon: Option<RECT>, monitor: RECT, size: i32) -> (RECT, bool) {
    match icon {
        Some(icon) if on_dock_monitor => (icon, true),
        _ => {
            let cx = (monitor.left + monitor.right) / 2;
            (RECT { left: cx - size / 2, top: monitor.bottom - size, right: cx + size / 2, bottom: monitor.bottom }, false)
        }
    }
}

/// Only a real window snapshot can cover the window during a handoff.
struct Source {
    width: i32,
    height: i32,
    bitmap: isize,
    d2d: Option<ID2D1Bitmap>,
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: the bitmap is a copy this module owns.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(windows::Win32::Graphics::Gdi::HBITMAP(
                self.bitmap as *mut c_void,
            ));
        }
    }
}

// Let the real icon show through as the last few rows converge.
// On restore, keep the snapshot solid while the app repaints, then
// dissolve it over the live window during the rest of the linger.
fn picture_opacity(t: f32, since_restore_ms: f32) -> f32 {
    (1.0 - smoothstep(0.80, 1.0, t))
        * (1.0 - smoothstep(90.0, RESTORE_LINGER_MS as f32, since_restore_ms))
}

struct Run {
    owner: isize,
    source: Source,
    /// The window's rect and the target's, in screen coordinates.
    window: RECT,
    target: RECT,
    genie: bool,
    /// Coming out of the icon rather than going in.
    reverse: bool,
    initial_progress: f32,
    started: Option<Instant>,
    duration_ms: u32,
    then: Option<Box<dyn FnOnce()>>,
    /// When the restore callback returned (or the minimize completed).
    finished_at: Rc<Cell<Option<Instant>>>,
    linger_ms: u64,
}

impl Run {
    fn progress(&self, now: Instant) -> f32 {
        frame_progress(self.initial_progress, self.started, now, self.duration_ms)
    }
}

fn frame_progress(initial: f32, started: Option<Instant>, now: Instant, duration_ms: u32) -> f32 {
    let elapsed = started.map_or(0.0, |start| now.saturating_duration_since(start).as_secs_f32());
    (initial + elapsed * 1000.0 / duration_ms.max(1) as f32).min(1.0)
}

/// The click-through window over one monitor that the effect plays on.
struct Overlay {
    hwnd: HWND,
    gpu: Option<GpuSurface>,
    monitor: RECT,
    runs: Vec<Run>,
    ping: Option<(HWND, Instant, u32)>,
    opening: Option<opening::Opening>,
}

thread_local! {
    static OVERLAYS: RefCell<Vec<Overlay>> = const { RefCell::new(Vec::new()) };
}

fn create_overlay(monitor: RECT) -> Option<Overlay> {
    if !gpu::is_enabled() {
        return None;
    }
    let (w, h) = (monitor.right - monitor.left, monitor.bottom - monitor.top);
    // SAFETY: registers a class and creates a hidden pop-up on this
    // thread; every pointer passed is a static or a live local.
    unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).ok()?;
        let hinstance = windows::Win32::Foundation::HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(overlay_proc),
            hInstance: hinstance,
            lpszClassName: w!("GroveShellGenie"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP,
            w!("GroveShellGenie"),
            w!(""),
            WS_POPUP,
            monitor.left,
            monitor.top,
            w,
            h,
            None,
            None,
            hinstance,
            None,
        )
        .ok()?;
        // Opening and genie share this HWND. DWM must not replay a
        // previous monitor-sized frame as the overlay comes and goes.
        super::disable_native_transitions(hwnd);
        let gpu = gpu::create_surface(hwnd, w, h);
        if gpu.is_none() {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            return None;
        }
        Some(Overlay { hwnd, gpu, monitor, runs: Vec::new(), ping: None, opening: None })
    }
}

fn overlay_for(monitor: RECT) -> Option<HWND> {
    OVERLAYS.with(|o| {
        let mut overlays = o.borrow_mut();
        if !overlays.iter().any(|ov| ov.monitor == monitor) {
            overlays.push(create_overlay(monitor)?);
        }
        Some(overlays.iter().find(|ov| ov.monitor == monitor)?.hwnd)
    })
}

fn present(hwnd: HWND, monitor: RECT) {
    // The first frame goes in before the window shows, so it never
    // appears with nothing (or an old frame) on it.
    frame(hwnd);
    // Focus can change between selecting the window and drawing the first
    // frame. Do not reshow an overlay that frame() just retired.
    if !OVERLAYS.with(|o| o.borrow().iter().any(|ov| {
        ov.hwnd == hwnd && (!ov.runs.is_empty() || ov.ping.is_some() || ov.opening.is_some())
    })) { return; }
    // SAFETY: this module's own window, shown without activating.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            monitor.left,
            monitor.top,
            monitor.right - monitor.left,
            monitor.bottom - monitor.top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // Frames in step with the display; a timer only if that cannot start.
    if !super::frame_clock::subscribe(hwnd, WM_GENIE_FRAME) {
        // SAFETY: this module's own window.
        unsafe {
            SetTimer(hwnd, FRAME_TIMER, motion::FRAME_INTERVAL_MS, None);
        }
    }
}

/// Brief, non-activating accent outline on the destination display.
pub(crate) fn ping(target: HWND) {
    let duration = motion::effective_ms(260);
    if duration == 0 { return; }
    let mut rect = RECT::default();
    // SAFETY: query only. A window closed during the slide gets no cue.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(target, &mut rect) }.is_err() { return; }
    let monitor = monitor_of(rect);
    let Some(hwnd) = overlay_for(monitor) else { return };
    OVERLAYS.with(|o| {
        if let Some(ov) = o.borrow_mut().iter_mut().find(|ov| ov.hwnd == hwnd) {
            ov.ping = Some((target, Instant::now(), duration));
        }
    });
    present(hwnd, monitor);
}

/// Plays `run` on `monitor`'s overlay, or hands it back when there is no
/// overlay to play it on.
fn play(monitor: RECT, mut run: Run) -> Result<(), Run> {
    let hwnd = overlay_for(monitor);
    let Some(hwnd) = hwnd else { return Err(run) };
    OVERLAYS.with(|o| {
        if let Some(overlay) = o.borrow_mut().iter_mut().find(|ov| ov.hwnd == hwnd) {
            overlay.opening = None;
            // A second dock click must not leave a second copy of the
            // same window playing over the first.
            if let Some(index) = overlay.runs.iter().position(|old| old.owner == run.owner) {
                let old = overlay.runs.remove(index);
                if old.finished_at.get().is_none() && old.genie == run.genie {
                    let p = old.progress(Instant::now());
                    run.initial_progress = if old.reverse == run.reverse { p } else { 1.0 - p };
                    run.source = old.source;
                    run.target = old.target;
                    run.window = old.window;
                }
            }
            overlay.runs.push(run);
        }
    });
    present(hwnd, monitor);
    Ok(())
}

fn d2d(r: RECT, origin: RECT) -> D2D_RECT_F {
    D2D_RECT_F {
        left: (r.left - origin.left) as f32,
        top: (r.top - origin.top) as f32,
        right: (r.right - origin.left) as f32,
        bottom: (r.bottom - origin.top) as f32,
    }
}

/// Draws `picture` (`pw` × `ph`) poured along `rows`, the edges from
/// [`genie_strips`], relative to the overlay at `origin`.
///
/// Each band is a trapezoid between two rows, filled with the matching
/// slice of the picture. Filling geometry, unlike drawing a bitmap into a
/// rectangle, is antialiased, and following both rows' ends rather than
/// their average keeps the curved sides smooth instead of stepped.
fn draw_genie(
    ctx: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    picture: &ID2D1Bitmap,
    pw: f32,
    ph: f32,
    opacity: f32,
    rows: &[(f32, f32, f32)],
    origin: RECT,
) {
    use windows::Foundation::Numerics::Matrix3x2;
    use windows::Win32::Graphics::Direct2D::Common::{D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D_POINT_2F};
    use windows::Win32::Graphics::Direct2D::{
        D2D1_BITMAP_BRUSH_PROPERTIES1, D2D1_EXTEND_MODE_CLAMP, D2D1_INTERPOLATION_MODE_LINEAR,
    };
    let (ox, oy) = (origin.left as f32, origin.top as f32);
    let bands = rows.len().saturating_sub(1).max(1) as f32;
    let band = ph / bands;
    // SAFETY: drawing between BeginDraw/EndDraw with a bitmap made on
    // this context; every interface is released on drop.
    unsafe {
        let Ok(factory) = ctx.GetFactory() else { return };
        let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
            extendModeX: D2D1_EXTEND_MODE_CLAMP,
            extendModeY: D2D1_EXTEND_MODE_CLAMP,
            interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
        };
        let Ok(brush) = ctx.CreateBitmapBrush(picture, Some(&props), None) else { return };
        brush.SetOpacity(opacity);
        for (i, pair) in rows.windows(2).enumerate() {
            let (top, bottom) = (pair[0], pair[1]);
            // Shared pixel boundaries keep antialiasing on the outer
            // contour without double-blending adjacent translucent rows.
            let (y0, y1) = ((top.0 - oy).round(), (bottom.0 - oy).round());
            if y1 <= y0 {
                continue;
            }
            let Ok(geometry) = factory.CreatePathGeometry() else { continue };
            let Ok(sink) = geometry.Open() else { continue };
            sink.BeginFigure(D2D_POINT_2F { x: top.1 - ox, y: y0 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&[
                D2D_POINT_2F { x: top.2 - ox, y: y0 },
                D2D_POINT_2F { x: bottom.2 - ox, y: y1 },
                D2D_POINT_2F { x: bottom.1 - ox, y: y1 },
            ]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_err() {
                continue;
            }
            // The band's slice of the picture, stretched over the band's
            // average width.
            let left = (top.1 + bottom.1) / 2.0 - ox;
            let width = ((top.2 + bottom.2) / 2.0 - ox - left).max(0.01);
            let sx = width / pw.max(1.0);
            // Keep sampling continuous even as the raster edges round.
            // Shear the texture along the band's centre line.
            let sy = (bottom.0 - top.0) / band;
            let shift = ((bottom.1 - top.1) + (bottom.2 - top.2)) * 0.5;
            let shear = shift / band;
            brush.SetTransform(&Matrix3x2 {
                M11: sx,
                M12: 0.0,
                M21: shear,
                M22: sy,
                M31: left - (i as f32 + 0.5) * shift,
                M32: top.0 - oy - i as f32 * band * sy,
            });
            ctx.FillGeometry(&geometry, &brush, None);
        }
    }
}

// SW_RESTORE can pump messages or block for longer than the entire fade.
// Only this run shares the clock with its callback, so a reversal while
// the app is restoring cannot start a fade on the replacement animation.
fn hand_over(restore: impl FnOnce(), finished_at: &Cell<Option<Instant>>) {
    restore();
    finished_at.set(Some(Instant::now()));
}

// Allow for a pixel or two of DPI rounding between the placement and
// the visible frame. A maximize, snap or drag invalidates the old image.
fn covers_restored_frame(snapshot: RECT, live: RECT) -> bool {
    snapshot.left.abs_diff(live.left) <= 2 && snapshot.top.abs_diff(live.top) <= 2
        && snapshot.right.abs_diff(live.right) <= 2 && snapshot.bottom.abs_diff(live.bottom) <= 2
}

/// One frame on overlay `hwnd`: draws every run where it is now, and
/// finishes the runs that are done.
fn frame(hwnd: HWND) {
    let mut hide = false;
    let finished = OVERLAYS.with(|o| {
        let mut overlays = o.borrow_mut();
        let Some(overlay) = overlays.iter_mut().find(|ov| ov.hwnd == hwnd) else { return Vec::new() };
        if overlay.runs.is_empty() && overlay.ping.is_none() && overlay.opening.is_none() {
            return Vec::new();
        }
        // Sample once so a slow draw cannot skip the final frame.
        let now = Instant::now();
        let origin = overlay.monitor;
        // A rejected minimize or a quick external restore must not leave
        // a second copy flying over the live window. The first draw is
        // deliberately made before the dock minimizes it.
        overlay.runs.retain(|run| {
            let target = HWND(run.owner as _);
            if run.reverse {
                // DWM may not have published a frame yet. Keep the cover
                // until it does, subject to the normal bounded fade.
                return run.finished_at.get().is_none()
                    || visible_frame(target).is_none_or(|live| covers_restored_frame(run.window, live));
            }
            // SAFETY: query only. A destroyed window is no longer iconic.
            run.started.is_none() || unsafe { IsIconic(target).as_bool() }
        });
        if overlay.opening.as_ref().is_some_and(|opening| !opening.draw(now)) {
            overlay.opening = None;
        }
        let ring = overlay.ping.and_then(|(target, start, duration)| {
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetForegroundWindow};
            let t = now.duration_since(start).as_secs_f32() * 1000.0 / duration as f32;
            let mut r = RECT::default();
            // SAFETY: query only. Stop on focus loss or destruction.
            if t >= 1.0 || unsafe { GetForegroundWindow() != target || GetWindowRect(target, &mut r).is_err() } {
                return None;
            }
            r.left = r.left.max(origin.left) + 3;
            r.top = r.top.max(origin.top) + 3;
            r.right = r.right.min(origin.right) - 3;
            r.bottom = r.bottom.min(origin.bottom) - 3;
            Some((d2d(r, origin), (std::f32::consts::PI * t).sin()))
        });
        if ring.is_none() { overlay.ping = None; }
        if let Some(surface) = overlay.gpu.as_ref() {
            let runs = &mut overlay.runs;
            gpu::redraw(surface, |ctx| {
                gpu::clear_transparent(ctx);
                for run in runs.iter_mut() {
                    let p = run.progress(now);
                    let phase = if run.reverse { 1.0 - p } else { p };
                    // The genie already eases its bend and slide separately.
                    let t = if run.genie { phase } else { motion::ease_in_out_cubic(phase) };
                    let Source { width, height, bitmap, d2d: made } = &mut run.source;
                    if made.is_none() {
                        *made = gpu::bitmap_from_hbitmap_opaque(
                            ctx,
                            windows::Win32::Graphics::Gdi::HBITMAP(*bitmap as *mut c_void),
                        );
                    }
                    let Some(picture) = made.as_ref() else { continue };
                    let (pw, ph) = (*width as f32, *height as f32);
                    let elapsed = run.finished_at.get().map_or(0.0, |at| now.duration_since(at).as_secs_f32() * 1000.0);
                    let opacity = picture_opacity(t, elapsed);
                    if opacity <= 0.0 {
                        continue;
                    }
                    // The full-size handoff is one undistorted bitmap.
                    if run.genie && t > 0.0 {
                        let strips = strips_for(run.window.bottom - run.window.top);
                        let rows = genie_strips(run.window, run.target, t, strips);
                        draw_genie(ctx, picture, pw, ph, opacity, &rows, origin);
                    } else {
                        let dest = d2d(scale_rect(run.window, run.target, t), origin);
                        // SAFETY: as above.
                        unsafe {
                            ctx.DrawBitmap(picture, Some(&dest), opacity, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
                        }
                    }
                }
                if let Some((rect, strength)) = ring {
                    let accent = super::design::color::accent();
                    gpu::stroke_rounded_rect(ctx, rect, 8.0, accent, 0.14 * strength, 7.0);
                    gpu::stroke_rounded_rect(ctx, rect, 8.0, accent, 0.85 * strength, 2.5);
                }
            });
        }
        // Runs that have just reached their end hand over (a restore
        // shows its window now, under the last frame), then linger.
        let presented = Instant::now();
        let mut handovers = Vec::new();
        for run in overlay.runs.iter_mut() {
            // Surface setup and the initial upload cost no animation time.
            if run.started.is_none() {
                run.started = Some(presented);
                continue;
            }
            if run.finished_at.get().is_none() && run.progress(now) >= 1.0 {
                if let Some(then) = run.then.take() {
                    handovers.push((then, Rc::clone(&run.finished_at)));
                } else if !run.reverse {
                    run.finished_at.set(Some(presented));
                }
            }
        }
        overlay
            .runs
            .retain(|r| r.finished_at.get().is_none_or(|at| now.saturating_duration_since(at).as_millis() < r.linger_ms as u128));
        hide = overlay.runs.is_empty() && overlay.ping.is_none() && overlay.opening.is_none();
        handovers
    });
    // Outside the borrow: hiding or restoring can re-enter window procedures.
    if hide {
        super::frame_clock::unsubscribe(hwnd);
        // SAFETY: this module's own window.
        unsafe {
            let _ = KillTimer(hwnd, FRAME_TIMER);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    for (then, finished_at) in finished {
        hand_over(then, &finished_at);
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_TIMER if wparam.0 == FRAME_TIMER => {
            frame(hwnd);
            LRESULT(0)
        }
        WM_GENIE_FRAME => {
            super::frame_clock::ack(hwnd);
            frame(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Whether the dock's own effect is wanted now: a dock on the desktop,
/// and an effect chosen.
pub(crate) fn effect_wanted() -> bool {
    matches!(super::state::dock_mode().as_str(), "always" | "autohide")
        && super::state::dock_features().minimize_effect != "off"
}

/// Turns Windows' own minimize animation off while the dock's effect is
/// wanted, and back to the user's setting when it is not. Run at start
/// and on every config reload; a record left by a crashed session is put
/// back here too when the effect is no longer wanted.
pub(crate) fn sync_system_animation() {
    if effect_wanted() {
        if !groveshell_common::min_animate::suppress() {
            tracing::warn!("could not turn off Windows' minimize animation; both will play");
        }
    } else if groveshell_common::min_animate::is_recorded() {
        groveshell_common::min_animate::restore();
    }
}

/// Puts Windows' minimize animation back as the user had it. Run on quit.
pub(crate) fn give_back_system_animation() {
    groveshell_common::min_animate::restore();
}

fn visible_frame(hwnd: HWND) -> Option<RECT> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    let mut frame = RECT::default();
    // SAFETY: plain queries. The output buffer is a live RECT of the requested size.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        DwmGetWindowAttribute(
            hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut frame as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        ).ok()?;
    }
    (frame.right > frame.left && frame.bottom > frame.top).then_some(frame)
}

/// The rect a window minimized from `hwnd` had when it was last shown,
/// in screen coordinates.
pub(super) fn normal_rect(hwnd: HWND) -> Option<RECT> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED};
    // Before minimize, rcNormalPosition is the *unmaximized* rect.
    // Use the visible frame that supplied the bitmap while it exists.
    if let Some(frame) = visible_frame(hwnd) {
        return Some(frame);
    }
    let mut placement = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: plain queries into live locals.
    unsafe {
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        // The placement is in work-area coordinates. The window itself
        // identifies the pre-minimize monitor even at a display boundary.
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        if placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0
            || windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool()
        {
            return Some(info.rcWork);
        }
        let dx = info.rcWork.left - info.rcMonitor.left;
        let dy = info.rcWork.top - info.rcMonitor.top;
        let r = placement.rcNormalPosition;
        // The picture shows only the visible frame (see
        // `last_seen::visible_part`), so the effect plays over that too,
        // and hands over exactly where the restored window is drawn.
        let inset = super::last_seen::frame_insets(hwnd.0 as isize).unwrap_or_default();
        Some(RECT {
            left: r.left + dx + inset.left,
            top: r.top + dy + inset.top,
            right: r.right + dx - inset.right,
            bottom: r.bottom + dy - inset.bottom,
        })
    }
}

fn monitor_of(rect: RECT) -> RECT {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: plain queries into live locals.
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    info.rcMonitor
}

fn source_for(hwnd: isize) -> Option<Source> {
    let (width, height, bitmap) = super::last_seen::copy_of(hwnd)?;
    Some(Source { width, height, bitmap, d2d: None })
}

fn duration() -> u32 {
    motion::effective_ms(DURATION_MS)
}

/// The mouse went down at screen `point`: if that is a window's minimize
/// button, its picture is taken now, while it is still on screen, so the
/// effect plays the window as it looks at this moment.
pub(crate) fn on_press(point: windows::Win32::Foundation::POINT) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, SendMessageTimeoutW, WindowFromPoint, GA_ROOT, HTMINBUTTON, SMTO_ABORTIFHUNG, WM_NCHITTEST,
    };
    if !effect_wanted() || super::fullscreen::point_covered(point) {
        return;
    }
    // SAFETY: plain queries; the hit test is bounded and skips a hung app.
    unsafe {
        let root = GetAncestor(WindowFromPoint(point), GA_ROOT);
        if root.is_invalid() {
            return;
        }
        let packed = ((point.y as u16 as isize) << 16) | point.x as u16 as isize;
        let mut hit = 0usize;
        let answered = SendMessageTimeoutW(
            root,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(packed),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut hit),
        );
        if answered.0 != 0 && hit as u32 == HTMINBUTTON {
            super::last_seen::capture_now(root.0 as isize);
        }
    }
}

/// Submit the covering frame before the application disappears. The
/// out-of-context WinEvent alone arrives too late for dock actions.
pub(crate) fn minimize_from_dock(hwnd: isize) {
    super::last_seen::capture_now(hwnd);
    on_minimize_start(hwnd);
    // SAFETY: ordinary minimize of the selected top-level window.
    unsafe {
        let _ = ShowWindow(HWND(hwnd as _), SW_MINIMIZE);
    }
}

/// A window has begun minimizing: plays it into its dock icon (or down
/// to the bottom of its screen, off the dock's monitor).
pub(crate) fn on_minimize_start(hwnd: isize) {
    if !effect_wanted() || duration() == 0 {
        return;
    }
    let handle = HWND(hwnd as *mut c_void);
    let Some(window) = normal_rect(handle) else { return };
    let monitor = monitor_of(window);
    if super::fullscreen::fills(window, monitor) { return; }
    let dock = super::desktop_dock::icon_for_window(hwnd, monitor);
    let on_dock_monitor = dock.is_some();
    let dpi = super::dock::screen_context(handle).2;
    let size = super::state::scaled(AWAY_SIZE, dpi);
    let (target, toward_icon) = minimize_target(on_dock_monitor, dock.as_ref().map(|d| d.rect), monitor, size);
    let Some(source) = source_for(hwnd) else { return };
    let genie = toward_icon && super::state::dock_features().minimize_effect == "genie";
    let _ = play(
        monitor,
        Run {
            owner: hwnd,
            source,
            window,
            target,
            genie,
            reverse: false,
            initial_progress: 0.0,
            started: None,
            duration_ms: duration(),
            then: None,
            finished_at: Rc::default(),
            linger_ms: 0,
        },
    );
}

/// The dock is restoring minimized window `hwnd`: plays it out of its
/// icon or the local screen edge, then runs `finish` to restore it. `Err`, with
/// `finish` untouched, when there is nothing to play; the caller then
/// restores it at once.
pub(crate) fn restore_from_dock(hwnd: isize, finish: Box<dyn FnOnce()>) -> Result<(), Box<dyn FnOnce()>> {
    if !effect_wanted() || duration() == 0 {
        return Err(finish);
    }
    let handle = HWND(hwnd as *mut c_void);
    let Some(window) = normal_rect(handle) else { return Err(finish) };
    let monitor = monitor_of(window);
    if super::fullscreen::fills(window, monitor) { return Err(finish); }
    let dock = super::desktop_dock::icon_for_window(hwnd, monitor);
    let Some(source) = source_for(hwnd) else {
        // Tray apps and windows already minimized at shell startup may
        // have no picture. Animate the live surface as soon as it exists.
        if let Some(dock) = dock {
            super::dock_bounce::start_launch(dock.key);
        }
        finish();
        animate_open(handle);
        return Ok(());
    };
    // A window on a dockless monitor returns along the same local path
    // it took on minimize. Only a real icon can anchor the genie bend.
    let size = super::state::scaled(AWAY_SIZE, super::dock::screen_context(handle).2);
    let (target, toward_icon) = minimize_target(dock.is_some(), dock.map(|d| d.rect), monitor, size);
    let genie = toward_icon && super::state::dock_features().minimize_effect == "genie";
    play(
        monitor,
        Run {
            owner: hwnd,
            source,
            window,
            target,
            genie,
            reverse: true,
            initial_progress: 0.0,
            started: None,
            duration_ms: duration(),
            then: Some(finish),
            finished_at: Rc::default(),
            linger_ms: RESTORE_LINGER_MS,
        },
    )
    .map_err(|mut run| run.then.take().unwrap_or_else(|| Box::new(|| {})))
}

thread_local! {
    static HOOK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// Listens for windows starting to minimize.
pub(crate) fn install_hook() {
    use windows::Win32::UI::Accessibility::SetWinEventHook;
    const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
    const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
    // SAFETY: `minimize_proc` is valid for the process lifetime;
    // out-of-context events arrive on this thread's message loop.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZESTART,
            None,
            Some(minimize_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    HOOK.with(|h| h.set(hook.0 as isize));
}

pub(crate) fn uninstall_hook() {
    let hook = HOOK.with(|h| h.replace(0));
    if hook != 0 {
        // SAFETY: the handle came from `SetWinEventHook` above.
        unsafe {
            let _ = windows::Win32::UI::Accessibility::UnhookWinEvent(windows::Win32::UI::Accessibility::HWINEVENTHOOK(
                hook as *mut c_void,
            ));
        }
    }
}

unsafe extern "system" fn minimize_proc(
    _hook: windows::Win32::UI::Accessibility::HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    const OBJID_WINDOW: i32 = 0;
    // SAFETY: query only. Ignore late events for a window already restored.
    if id_object == OBJID_WINDOW && !hwnd.is_invalid() && IsIconic(hwnd).as_bool() {
        // The dock already submitted this animation. Do not recapture or
        // restart it when Windows delivers the matching notification.
        if OVERLAYS.with(|o| o.borrow().iter().any(|ov| {
            ov.runs.iter().any(|r| r.owner == hwnd.0 as isize && !r.reverse)
        })) {
            return;
        }
        on_minimize_start(hwnd.0 as isize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: RECT = RECT { left: 200, top: 100, right: 1000, bottom: 700 };
    const TO: RECT = RECT { left: 900, top: 1000, right: 948, bottom: 1048 };

    #[test]
    fn maximize_or_resize_retires_the_old_restore_picture() {
        let maximized = RECT { left: 0, top: 32, right: 1920, bottom: 1000 };
        assert!(covers_restored_frame(FROM, RECT { top: 101, ..FROM }));
        assert!(!covers_restored_frame(FROM, maximized));
        assert!(!covers_restored_frame(maximized, FROM));
        assert!(!covers_restored_frame(FROM, RECT { right: 1200, ..FROM }));
    }

    #[test]
    fn restore_keeps_the_snapshot_opaque_through_reentrant_frames() {
        let finished = Cell::new(None);
        let mut returned = Instant::now();
        hand_over(|| {
            assert_eq!(finished.get(), None);
            returned = Instant::now();
        }, &finished);
        assert!(finished.get().unwrap() >= returned);
    }

    #[test]
    fn timing_starts_after_upload_and_preserves_partial_progress() {
        use std::time::Duration;
        let start = Instant::now();
        let later = start + Duration::from_micros(50_500);
        assert_eq!(frame_progress(0.0, None, later, 400), 0.0);
        let p = frame_progress(0.0, Some(start), later, 400);
        assert!((p - 0.12625).abs() < 0.00001);
        assert_eq!(frame_progress(1.0 - p, None, later, 400), 1.0 - p);
        assert_eq!(frame_progress(1.0 - p, Some(start), later + Duration::from_millis(1), 400), 1.0);
    }

    #[test]
    fn snapshot_fades_only_near_the_icon_or_after_restore() {
        assert_eq!(picture_opacity(0.0, 0.0), 1.0);
        assert_eq!(picture_opacity(0.8, 0.0), 1.0);
        assert!((picture_opacity(0.9, 0.0) - 0.5).abs() < 0.001);
        assert_eq!(picture_opacity(1.0, 0.0), 0.0);
        assert_eq!(picture_opacity(0.0, 90.0), 1.0);
        assert!((picture_opacity(0.0, 125.0) - 0.5).abs() < 0.001);
        assert_eq!(picture_opacity(0.0, RESTORE_LINGER_MS as f32), 0.0);
    }

    #[test]
    fn rows_stay_ordered_throughout_the_slide() {
        for from in [FROM, RECT { left: 0, top: 0, right: 1920, bottom: 1080 }] {
            for tick in 0..=100 {
                let rows = genie_strips(from, TO, tick as f32 / 100.0, MAX_STRIPS);
                assert!(rows.windows(2).all(|pair| pair[0].0 < pair[1].0));
                assert!(rows.iter().all(|&(_, left, right)| left < right));
            }
        }
    }

    #[test]
    fn genie_starts_as_the_window() {
        let rows = genie_strips(FROM, TO, 0.0, 48);
        assert_eq!(rows.len(), 49);
        assert!((rows[0].0 - FROM.top as f32).abs() < 0.01);
        assert!((rows[48].0 - FROM.bottom as f32).abs() < 0.01);
        for (_, l, r) in &rows {
            assert!((l - FROM.left as f32).abs() < 0.01 && (r - FROM.right as f32).abs() < 0.01);
        }
    }

    #[test]
    fn genie_ends_in_the_icon() {
        for (y, l, r) in genie_strips(FROM, TO, 1.0, 48) {
            assert!(y >= TO.top as f32 - 0.01 && y <= TO.bottom as f32 + 0.01, "y {y}");
            assert!(l >= TO.left as f32 - 0.01 && r <= TO.right as f32 + 0.01, "{l}..{r}");
        }
    }

    #[test]
    fn genie_bottom_arrives_first() {
        let rows = genie_strips(FROM, TO, 0.5, 48);
        let width = |row: &(f32, f32, f32)| row.2 - row.1;
        let target = (TO.right - TO.left) as f32;
        assert!((width(&rows[48]) - target).abs() < (width(&rows[0]) - target).abs());
        // The bottom edge has travelled further down than the top.
        assert!(rows[48].0 - FROM.bottom as f32 > rows[0].0 - FROM.top as f32);
    }

    #[test]
    fn tall_windows_get_fine_bands() {
        assert_eq!(strips_for(100), MIN_STRIPS, "a short window still gets a smooth curve");
        assert_eq!(strips_for(900), 150, "one band per 6px");
        assert_eq!(strips_for(4000), MAX_STRIPS);
    }

    #[test]
    fn scale_rect_interpolates_linearly() {
        assert_eq!(scale_rect(FROM, TO, 0.0), FROM);
        assert_eq!(scale_rect(FROM, TO, 1.0), TO);
        assert_eq!(scale_rect(FROM, TO, 0.5), RECT { left: 550, top: 550, right: 974, bottom: 874 });
    }

    #[test]
    fn minimize_off_dock_monitor_shrinks_to_bottom_center() {
        let monitor = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let (target, toward_icon) = minimize_target(false, Some(TO), monitor, 64);
        assert_eq!(target, RECT { left: 2848, top: 1016, right: 2912, bottom: 1080 });
        assert!(!toward_icon);
        let (target, toward_icon) = minimize_target(true, Some(TO), monitor, 64);
        assert_eq!(target, TO);
        assert!(toward_icon);
        assert!(!minimize_target(true, None, monitor, 64).1, "no icon to aim at");
    }
}
