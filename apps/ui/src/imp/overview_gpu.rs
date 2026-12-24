//! GPU-composited visual tree for one monitor's Activities overview.
//! A root visual holding the backdrop, one visual per workspace card,
//! one per window preview, and the dash, strip and chrome above them.
//! `None`/absent anywhere in this module means "fall back to this
//! overview window's existing GDI painting, unchanged" — never a panic.

use std::ffi::c_void;

use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, DI_NORMAL, HICON, WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

use groveshell_motion::{lerp, RectF};

use super::gpu::{self, GpuSurface};
use super::overview::{CardAnim, ThumbAnim, WINDOW_HOVER_GLOW_DURATION};
use super::overview_layout::{layout_for_progress, live_inset, ride_card, thumb_alpha, thumb_rect};
use super::monitors::monitor_dpi;
use super::state::scaled;
use super::util::{ease_out, progress_dur};

/// Attaches `child` as the topmost child of `parent`, detaching it first.
///
/// `AddVisual` is **not** a no-op for a visual that is already a child:
/// DirectComposition rejects it with `E_INVALIDARG`. Relying on it to
/// re-insert meant every rebuild after the first silently failed to
/// attach or re-raise anything, so attachment and z-order stopped being
/// deterministic — a preview that dropped out of one rebuild and came
/// back never rendered again. `RemoveVisual` on a visual that is not a
/// child *is* a documented no-op, so detach-then-attach is safe for both
/// the first attach and every re-raise.
unsafe fn raise_child(parent: &windows::Win32::Graphics::DirectComposition::IDCompositionVisual2, child: &windows::Win32::Graphics::DirectComposition::IDCompositionVisual2) {
    let _ = parent.RemoveVisual(child);
    // `insertAbove = false` with a null reference appends to the end of
    // the child list, which is what composites on top. Passing `true`
    // puts it at the *beginning*, i.e. the bottom — which is what hid
    // every window preview behind its card.
    let _ = parent.AddVisual(child, false, None);
}

/// What a preview's surface should actually show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewSource {
    /// The captured bitmap of the window.
    Snapshot,
    /// A rounded chip with the window's title.
    TitleChip,
    /// A plain opaque plate, for a window DWM is previewing live.
    Backing,
}

/// Decides between them.
///
/// A minimized window is the case worth spelling out: DWM renders
/// nothing for one, so the capture taken for it is blank. Drawing it
/// anyway put a large grey gradient block where a preview should be —
/// and because a minimized window also gets no *live* DWM thumbnail
/// laid over the top, nothing ever corrected it.
///
/// A window with a live thumbnail gets neither. The thumbnail covers the
/// surface, but not opaquely: a Mica title bar comes through translucent.
/// Whatever is drawn here shows through it, and a capture is the wrong
/// thing to show — it is of the whole window where the live thumbnail is
/// of the client area, so the two never line up and every label in the
/// title bar appeared twice. The capture is also as old as the last time
/// the window was parked.
///
/// A minimized window's capture, when it has one, is the picture
/// `last_seen` kept from before the minimize; nothing ever captures a
/// window while it is minimized (that capture would be blank).
pub(crate) fn preview_source(live: bool, has_snapshot: bool) -> PreviewSource {
    if live {
        PreviewSource::Backing
    } else if has_snapshot {
        PreviewSource::Snapshot
    } else {
        PreviewSource::TitleChip
    }
}

/// Takes the entry matching `key` out of `pool`, but **only** if it also
/// satisfies `still_usable`.
///
/// The obvious spelling — `position(..).map(|i| pool.remove(i)).filter(..)`
/// — removes the entry *before* the filter rejects it, so a stale-sized
/// visual is dropped on the floor instead of being left for the caller to
/// `RemoveVisual`. `GpuSurface` has no `Drop`, and the root still holds
/// its own reference from the earlier `AddVisual`, so that orphan stays
/// in the composition tree compositing frozen content for the rest of
/// the session while nothing ever transforms it again.
fn take_reusable<T>(
    pool: &mut Vec<T>,
    key: impl Fn(&T) -> bool,
    still_usable: impl Fn(&T) -> bool,
) -> Option<T> {
    let i = pool.iter().position(&key)?;
    if !still_usable(&pool[i]) {
        return None;
    }
    Some(pool.remove(i))
}

/// The transform that maps a surface drawn at `natural` onto `target`.
///
/// Every visual in this module is painted once at its natural size and
/// then only transformed, so this is the single piece of arithmetic a
/// frame does per visual — which is why frame cost no longer depends on
/// how many windows are open. A degenerate natural rect yields scale 1
/// rather than an infinity that would poison the composition tree.
fn surface_transform(natural: RectF, target: RectF) -> Matrix3x2 {
    let sx = if natural.width().abs() > f64::EPSILON {
        target.width() / natural.width()
    } else {
        1.0
    };
    let sy = if natural.height().abs() > f64::EPSILON {
        target.height() / natural.height()
    } else {
        1.0
    };
    Matrix3x2 {
        M11: sx as f32,
        M12: 0.0,
        M21: 0.0,
        M22: sy as f32,
        M31: target.left as f32,
        M32: target.top as f32,
    }
}

fn offset_rect(r: RectF, dx: f64, dy: f64) -> RectF {
    RectF::new(r.left + dx, r.top + dy, r.right + dx, r.bottom + dy)
}

fn to_rect_f(r: RECT) -> RectF {
    RectF::new(r.left as f64, r.top as f64, r.right as f64, r.bottom as f64)
}

/// One window preview's own composited surface, painted once per
/// overview session at its *largest* size — its real on-screen rect, the
/// `p = 0` end of the flight, which is always the bigger one, so the
/// snapshot is never upscaled. Position, size and opacity are transforms
/// from there.
pub(crate) struct ThumbVisual {
    pub(crate) hwnd: isize,
    pub(crate) page: usize,
    pub(crate) natural: RectF,
    dpi: u32,
    // A window can be parked or restored while the carousel defers its
    // rebuild. Track what was painted separately from the slot geometry.
    painted: std::cell::Cell<Option<PreviewSource>>,
    pub(crate) surface: GpuSurface,
}

/// One workspace card: a visual showing the shared picture of the
/// desktop (`OverviewGpuState::desktop`), at the monitor's own size.
/// Position, zoom and corner rounding are applied per frame, never baked
/// into what is drawn.
pub(crate) struct CardVisual {
    pub(crate) page: usize,
    /// The rect the picture was painted at: the whole monitor. Every
    /// frame maps it onto wherever the layout says the card goes.
    pub(crate) natural: RectF,
    pub(crate) surface: GpuSurface,
}

/// One monitor overview's GPU state. `root`'s own surface holds the
/// backdrop, and is fully opaque for as long as the window is shown:
/// nothing in the open or close is a fade of the whole overview. The
/// first frame is a picture of the desktop, and everything after it is
/// that picture's parts moving. `cards` holds one entry per current `CardAnim`, kept in
/// sync by `rebuild_cards`. `chrome` holds the dock bar, search panel,
/// and drag ghost, and is kept re-inserted above every card visual (see
/// `rebuild_cards`) so it always composites on top — a card is a full,
/// opaque rounded rect, and without this the drag ghost and search
/// panel would render underneath whichever card visual they overlap.
pub(crate) struct OverviewGpuState {
    pub(crate) root: GpuSurface,
    /// The desktop as it looks with no windows on it, at the monitor's
    /// size. Never attached itself: every card is an alias of it.
    pub(crate) desktop: Option<GpuSurface>,
    /// Which capture `desktop` was last painted from, so it is uploaded
    /// once per capture rather than once per open.
    pub(crate) desktop_generation: std::cell::Cell<Option<u64>>,
    /// The accent outline on the card a dragged window is over, and the
    /// page it is on. Its own visual, because the cards share one
    /// picture and cannot be drawn on individually.
    pub(crate) card_glow: std::cell::RefCell<Option<GpuSurface>>,
    pub(crate) card_glow_page: std::cell::Cell<Option<usize>>,
    /// Whether the composed tree is showing yet. For the first moments
    /// after the window appears it is not, and only the live previews
    /// are: see `OverviewInstance::reveal_at`.
    pub(crate) revealed: std::cell::Cell<bool>,
    pub(crate) cards: Vec<CardVisual>,
    /// One visual per window preview, parented to the *root* rather than
    /// to its card: `update_transforms` applies the card's own affine to
    /// each preview itself, so parenting them to the card would apply
    /// that mapping twice.
    pub(crate) thumbs: Vec<ThumbVisual>,
    pub(crate) chrome: GpuSurface,
    pub(crate) scrim: Option<GpuSurface>,
    scrim_color: std::cell::Cell<Option<u32>>,
    /// The dash, lifted out of `chrome` so it can slide on the
    /// adjustment independently of the rest of the chrome. Populated in
    /// the dock-binding task; `None` until then, which `update_transforms`
    /// already tolerates.
    pub(crate) dash: Option<GpuSurface>,
    pub(crate) dash_natural: RectF,
    /// The workspace thumbnail strip. Same arrangement as `dash`.
    pub(crate) strip: Option<GpuSurface>,
    pub(crate) strip_natural: RectF,
    strip_live: std::cell::RefCell<Vec<(HWND, RECT, Option<RECT>)>>,
    /// The hover ring, drawn once at full strength and then *faded* by
    /// opacity rather than repainted.
    ///
    /// It used to be stroked onto the hovered preview's own surface,
    /// which meant re-stretching that window's capture on every frame of
    /// the 220ms ease — 5 to 20ms a tick against a 15ms budget, which is
    /// what made the overview feel heavy. Worse, a preview's surface is
    /// covered by its live DWM thumbnail, so the ring was invisible for
    /// every window that was not minimized.
    pub(crate) glow: Option<GpuSurface>,
    /// The slot the ring is currently painted for, so it is only
    /// repainted when the hovered preview actually changes.
    pub(crate) glow_slot: Option<(u32, isize, RectF)>,
    /// `(page_count, current, outlines hash)` the strip was last painted
    /// for. A `Cell` so the gate works from the shared borrows the paint
    /// paths hold.
    pub(crate) strip_state: std::cell::Cell<Option<(usize, usize, u64)>>,
    /// Whether the backdrop has been painted for this window yet.
    pub(crate) backdrop_painted: std::cell::Cell<bool>,
}

/// Creates the root/chrome surfaces for `hwnd` (both sized to the
/// overview window's full client area). Returns `None` if the
/// process-wide GPU setup isn't available, or if this specific
/// window's target/surface setup fails — either way the caller keeps
/// using GDI for this monitor's overview, unchanged.
/// Whether the overview's Direct2D renderer is used.
///
/// False from 2026-07-30 to 2026-10-13, for two stacked reasons. The
/// first was `create` asking for a second `IDCompositionTarget` on a
/// window that already had one, which always failed with
/// `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED`; that was fixed by making
/// the extra surfaces children (see `gpu::create_child_surface`). The
/// second was underneath it: the tree built, `BeginDraw` succeeded,
/// `paint_backdrop` filled the root opaque and opacity reached 1.0, and
/// the window still composited fully transparent.
///
/// The cause was the window keeping its GDI redirection bitmap so that
/// the per-frame GDI fallback could still paint it, while
/// DirectComposition composed the same HWND — an opaque redirection
/// bitmap in front of composed content renders that content invisible.
/// The four surfaces that always worked (bar, desktop dock, calendar,
/// quick settings) all set `WS_EX_NOREDIRECTIONBITMAP` and paint only
/// through D2D. The overview does the same now, and GDI is what it falls
/// back to when the process has no GPU at all (see `overview_ex_style`),
/// not a per-frame alternative on a composed window.
const OVERVIEW_GPU_ENABLED: bool = true;

/// The overview window's extended style.
///
/// `translucent` must be exactly `gpu::is_enabled()` at creation time,
/// and the result must be re-checked against the per-window surface — see
/// `desktop_dock`'s `create` for the established pattern. With no
/// redirection bitmap there is nothing for GDI to paint into, so a
/// per-window DirectComposition failure after a successful global check
/// would leave an invisible overview rather than a merely slow one.
pub(crate) fn overview_ex_style(translucent: bool) -> WINDOW_EX_STYLE {
    if translucent {
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP
    } else {
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED
    }
}

/// Whether the overview will actually render through DirectComposition.
///
/// The window style has to agree with this: `WS_EX_NOREDIRECTIONBITMAP`
/// is only safe when something is composing the window, because a window
/// without a redirection bitmap cannot be painted by GDI *at all*. Set
/// one without the other and the overview is invisible rather than merely
/// slow — which is exactly what happened when this flag went in.
#[allow(dead_code, reason = "the window style deliberately keys off gpu::is_enabled instead; kept as the single place that answers this question")]
pub(crate) fn enabled() -> bool {
    OVERVIEW_GPU_ENABLED && super::gpu::is_enabled()
}

pub(crate) fn create(hwnd: HWND, width: i32, height: i32) -> Option<OverviewGpuState> {
    if !OVERVIEW_GPU_ENABLED {
        return None;
    }
    let root = gpu::create_surface(hwnd, width, height)?;
    // A *child* surface: `root` already owns this window's one and only
    // composition target, and asking for a second would fail with
    // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` — which is exactly
    // what used to happen here, silently dropping every overview onto
    // the GDI fallback.
    let chrome = gpu::create_child_surface(width, height)?;
    // SAFETY: `root`/`chrome` were both just created above by this
    // module's own `gpu::create_surface` and are alive for as long as
    // the `OverviewGpuState` returned below is. `AddVisual` on a fresh,
    // never-attached visual simply attaches it.
    unsafe {
        let _ = root.visual().AddVisual(chrome.visual(), true, None);
    }
    // The dash gets its own full-window surface so it can slide on the
    // adjustment as a pure translation, without repainting anything.
    let dash = gpu::create_child_surface(width, height);
    if let Some(dash) = dash.as_ref() {
        // SAFETY: same device, same lifetime as `root`.
        unsafe {
            raise_child(root.visual(), dash.visual());
        }
    }
    // The workspace strip, on the same arrangement as the dash.
    let strip = gpu::create_child_surface(width, height);
    if let Some(strip) = strip.as_ref() {
        // SAFETY: same device, same lifetime as `root`.
        unsafe {
            raise_child(root.visual(), strip.visual());
        }
    }
    // A solid layer under search. Animate opacity without rerasterizing results.
    let scrim = gpu::create_child_surface(8, 8);
    if let Some(layer) = &scrim {
        gpu::set_opacity_uncommitted(layer, 0.);
        // SAFETY: this child belongs to the same compositor as the root.
        unsafe { raise_child(root.visual(), layer.visual()); }
    }
    // Re-raise the chrome so it stays above the dash.
    // SAFETY: as above.
    unsafe {
        raise_child(root.visual(), chrome.visual());
    }
    Some(OverviewGpuState {
        root,
        desktop: gpu::create_child_surface(width.max(1), height.max(1)),
        desktop_generation: std::cell::Cell::new(None),
        card_glow: std::cell::RefCell::new(None),
        card_glow_page: std::cell::Cell::new(None),
        revealed: std::cell::Cell::new(false),
        cards: Vec::new(),
        thumbs: Vec::new(),
        chrome,
        scrim,
        scrim_color: Default::default(),
        dash,
        dash_natural: RectF::new(0.0, 0.0, width as f64, height as f64),
        strip,
        strip_live: Default::default(),
        strip_natural: RectF::new(0.0, 0.0, width as f64, height as f64),
        glow: None,
        glow_slot: None,
        strip_state: std::cell::Cell::new(None),
        backdrop_painted: std::cell::Cell::new(false),
    })
}

/// Rebuilds `state.cards` to have exactly one entry per `cards`, reusing
/// the visuals of pages that still exist.
pub(crate) fn rebuild_cards(state: &mut OverviewGpuState, cards: &[CardAnim]) {
    let mut old_cards = std::mem::take(&mut state.cards);
    let mut rebuilt = Vec::with_capacity(cards.len());
    if let Some(desktop) = state.desktop.as_ref() {
        let natural = RectF::new(0.0, 0.0, desktop.width() as f64, desktop.height() as f64);
        for card in cards {
            let reused = take_reusable(&mut old_cards, |cv| cv.page == card.page, |_| true);
            let card_visual = match reused {
                Some(cv) => cv,
                None => match gpu::create_alias_surface(desktop) {
                    Some(surface) => CardVisual { page: card.page, natural, surface },
                    None => continue,
                },
            };
            rebuilt.push(card_visual);
        }
    }
    // Anything left in `old_cards` is a page that no longer exists.
    // Dropping the Rust wrapper only releases *our* COM reference;
    // `state.root`'s visual still holds its own from `AddVisual`, so
    // without an explicit `RemoveVisual` the orphan would stay in the
    // composition tree, compositing where it was last put.
    for stale in &old_cards {
        // SAFETY: `stale.surface.visual()` was attached to
        // `state.root.visual()` by an earlier call to this function (or
        // never attached, in which case `RemoveVisual` is a documented
        // no-op). `state.root` is alive for as long as `state` is.
        unsafe {
            let _ = state.root.visual().RemoveVisual(stale.surface.visual());
        }
    }
    state.cards = rebuilt;
    restack(state);
}

/// Points the whole-card outline at `page`, or hides it. Painted once at
/// the picker card's size; `update_transforms` keeps it on its card.
pub(crate) fn set_card_glow(state: &OverviewGpuState, monitor: &str, page: Option<usize>, intensity: f64) {
    let mut slot = state.card_glow.borrow_mut();
    let Some(page) = page else {
        if let Some(glow) = slot.as_ref() {
            gpu::set_opacity(glow, 0.0);
        }
        state.card_glow_page.set(None);
        return;
    };
    let (card, _) = super::overview::card_layout(monitor);
    let (w, h) = ((card.right - card.left).max(1), (card.bottom - card.top).max(1));
    if !slot.as_ref().is_some_and(|g| g.width() == w && g.height() == h) {
        if let Some(old) = slot.as_ref() {
            // SAFETY: attached below by an earlier call; a no-op otherwise.
            unsafe {
                let _ = state.root.visual().RemoveVisual(old.visual());
            }
        }
        *slot = gpu::create_child_surface(w, h);
        let Some(glow) = slot.as_ref() else { return };
        let dpi = monitor_dpi(monitor);
        let stroke = 2.0f32;
        let full = D2D_RECT_F {
            left: stroke / 2.0,
            top: stroke / 2.0,
            right: w as f32 - stroke / 2.0,
            bottom: h as f32 - stroke / 2.0,
        };
        let radius = scaled(20, dpi) as f32; // the card's radius at rest
        gpu::redraw(glow, |ctx: &ID2D1DeviceContext| {
            gpu::clear_transparent(ctx);
            gpu::stroke_rounded_rect(ctx, full, radius, super::design::color::accent(), 1.0, stroke);
        });
        // `restack` puts it in its place, just above the cards, on the
        // next rebuild; until then it sits under the chrome.
        // SAFETY: same device and lifetime as `root`.
        unsafe {
            raise_child(state.root.visual(), glow.visual());
            if let Some(layer) = state.scrim.as_ref() {
            raise_child(state.root.visual(), layer.visual());
        }
        raise_child(state.root.visual(), state.chrome.visual());
        }
    }
    let Some(glow) = slot.as_ref() else { return };
    state.card_glow_page.set(Some(page));
    gpu::set_opacity(glow, intensity.clamp(0.0, 1.0) as f32);
}

/// Width of the hover ring, in 96-DPI units.
pub(crate) const HOVER_RING_DP: i32 = 3;

/// Points the hover ring at `slot` for `hwnd`, painting it only when the
/// hovered preview has actually changed, and fading it with `intensity`.
///
/// `None` fades it out. The ring is drawn into a surface the size of the
/// slot, so the per-frame cost is one `SetOpacity` — no bitmap work at
/// all.
pub(crate) fn set_hover_ring(
    state: &mut OverviewGpuState,
    hovered: Option<(u32, isize, RectF)>,
    intensity: f64,
) {
    let Some((dpi, hwnd, slot)) = hovered else {
        if let Some(glow) = state.glow.as_ref() {
            gpu::set_opacity(glow, 0.0);
        }
        state.glow_slot = None;
        return;
    };

    let (w, h) = (slot.width().round() as i32, slot.height().round() as i32);
    if w <= 0 || h <= 0 {
        return;
    }

    let changed = state.glow_slot != Some((dpi, hwnd, slot));
    if changed {
        let reusable = state
            .glow
            .as_ref()
            .is_some_and(|g| g.width() == w && g.height() == h);
        if !reusable {
            if let Some(old) = state.glow.as_ref() {
                // SAFETY: attached by an earlier call; `RemoveVisual` on
                // a detached visual is a documented no-op.
                unsafe {
                    let _ = state.root.visual().RemoveVisual(old.visual());
                }
            }
            state.glow = gpu::create_child_surface(w, h);
        }

        let Some(glow) = state.glow.as_ref() else { return };
        let radius = scaled(8, dpi) as f32; // THUMB_CORNER_RADIUS
        let stroke = scaled(HOVER_RING_DP, dpi) as f32;
        let full = D2D_RECT_F {
            left: stroke / 2.0,
            top: stroke / 2.0,
            right: w as f32 - stroke / 2.0,
            bottom: h as f32 - stroke / 2.0,
        };
        gpu::redraw(glow, |ctx: &ID2D1DeviceContext| {
            gpu::clear_transparent(ctx);
            // Full strength: the ease is carried by the visual's opacity.
            gpu::stroke_rounded_rect(ctx, full, radius, super::design::color::accent(), 1.0, stroke);
        });
        state.glow_slot = Some((dpi, hwnd, slot));
    }

    let Some(glow) = state.glow.as_ref() else { return };
    // SAFETY: same device and lifetime as `root`.
    unsafe {
        let _ = glow
            .visual()
            .SetTransform2(&surface_transform(RectF::new(0.0, 0.0, w as f64, h as f64), slot));
    }
    gpu::set_opacity(glow, intensity.clamp(0.0, 1.0) as f32);
    if changed {
        // SAFETY: as above.
        unsafe {
            raise_child(state.root.visual(), glow.visual());
        }
    }
}

/// Re-establishes the composition order, bottom to top: cards, then the
/// previews sitting on them, then the dash, the strip, and the chrome.
///
/// One function rather than a re-raise at the end of each rebuild,
/// because the order is a property of the whole tree and every partial
/// version of it has been wrong. `rebuild_cards` used to re-raise only
/// the cards, which lifted them above the previews and hid every one of
/// them behind an opaque card — visible only for windows that happened
/// to have a live DWM thumbnail painted over the top, so minimized
/// windows simply disappeared.
fn restack(state: &OverviewGpuState) {
    // SAFETY: every visual here belongs to the same device as `root` and
    // lives as long as `state`; `raise_child` detaches before attaching,
    // which is a no-op for a visual with no parent.
    unsafe {
        for card in &state.cards {
            raise_child(state.root.visual(), card.surface.visual());
        }
        if let Some(glow) = state.card_glow.borrow().as_ref() {
            raise_child(state.root.visual(), glow.visual());
        }
        for thumb in &state.thumbs {
            raise_child(state.root.visual(), thumb.surface.visual());
        }
        if let Some(glow) = state.glow.as_ref() {
            raise_child(state.root.visual(), glow.visual());
        }
        if let Some(dash) = state.dash.as_ref() {
            raise_child(state.root.visual(), dash.visual());
        }
        if let Some(strip) = state.strip.as_ref() {
            raise_child(state.root.visual(), strip.visual());
        }
        if let Some(layer) = state.scrim.as_ref() {
            raise_child(state.root.visual(), layer.visual());
        }
        raise_child(state.root.visual(), state.chrome.visual());
    }
}

/// Rebuilds `state.thumbs` to one visual per preview. Reuses an existing
/// surface when the same window on the same page still wants the same
/// natural size.
///
/// A visual's natural size is its `p = 0` rect — where the real window
/// sits on screen — because that is the larger end of the flight, so the
/// snapshot is scaled down rather than up. A preview with no `home`
/// (parked or minimized) has no such rect and takes its slot size.
pub(crate) fn rebuild_thumbs(state: &mut OverviewGpuState, dpi: u32, thumbs: &[ThumbAnim]) {
    let mut old = std::mem::take(&mut state.thumbs);
    let mut rebuilt = Vec::with_capacity(thumbs.len());

    for th in thumbs {
        let hwnd = th.hwnd.0 as isize;
        // `th.rect` is the preview's own grid slot — the same rect
        // hit-testing, the GDI painter and `update_transforms` all use.
        // A second geometry (`grid_slots`) used to size this fallback,
        // and because that one reserves no icon band and does not
        // aspect-fit, a parked preview was painted at cell aspect and
        // then non-uniformly scaled onto a window-aspect slot — visibly
        // stretched.
        let natural = match th.home {
            Some(home) => to_rect_f(home),
            None => to_rect_f(th.rect),
        };
        let (w, h) = (natural.width().round() as i32, natural.height().round() as i32);
        if w <= 0 || h <= 0 {
            continue;
        }

        let reused = take_reusable(
            &mut old,
            |tv| tv.hwnd == hwnd && tv.page == th.page,
            |tv| tv.surface.width() == w && tv.surface.height() == h && tv.dpi == dpi,
        );

        let visual = match reused {
            Some(tv) => tv,
            None => match gpu::create_child_surface(w, h) {
                Some(surface) => {
                    ThumbVisual { hwnd, page: th.page, natural, dpi, painted: std::cell::Cell::new(None), surface }
                }
                None => continue,
            },
        };
        // Re-evaluate captures on a rebuild. A window parked a second
        // time may have a different image at exactly the same dimensions.
        if visual.painted.get() != Some(PreviewSource::Backing) {
            visual.painted.set(None);
        }
        rebuilt.push(visual);
    }

    // Same reasoning as `rebuild_cards`: dropping the Rust wrapper only
    // releases our COM reference, so a stale child has to be detached
    // explicitly or it keeps compositing frozen content forever.
    for stale in &old {
        // SAFETY: `stale` was attached to the root by an earlier call;
        // `RemoveVisual` on a detached visual is a documented no-op.
        // Both outlive this call.
        unsafe {
            let _ = state.root.visual().RemoveVisual(stale.surface.visual());
        }
    }

    state.thumbs = rebuilt;
    restack(state);
}

/// Paints one preview's surface, once. Mirrors what `paint_card`'s
/// thumbnail loop used to draw into the card: the window's snapshot
/// rounded off, or a title chip when no pixels are available.
fn paint_thumb(thumb: &ThumbVisual, window: &ThumbAnim, source: PreviewSource) {
    let dpi = thumb.dpi;
    let radius = scaled(8, dpi) as f32; // THUMB_CORNER_RADIUS
    let full = D2D_RECT_F {
        left: 0.0,
        top: 0.0,
        right: thumb.natural.width() as f32,
        bottom: thumb.natural.height() as f32,
    };
    gpu::redraw_uncommitted(&thumb.surface, |ctx: &ID2D1DeviceContext| {
        thumb.painted.set(Some(source));
        // The surface is rounded off, so its corners must start empty.
        gpu::clear_transparent(ctx);
        let snapshot = match source {
            PreviewSource::Snapshot => super::overview::slot_scaled_snapshot(
                thumb.hwnd,
                thumb.natural.width().round() as i32,
                thumb.natural.height().round() as i32,
            ),
            PreviewSource::TitleChip => None,
            PreviewSource::Backing => {
                gpu::fill_rounded_rect(ctx, full, radius, super::design::color::surface_base());
                return;
            }
        };
        match snapshot.and_then(|h| gpu::bitmap_from_hbitmap(ctx, HBITMAP(h as *mut c_void))) {
            Some(bitmap) => gpu::draw_rounded_bitmap(ctx, full, radius, &bitmap),
            None => {
                // No picture to show (minimized since before the shell
                // started, say): the app's own icon, large, with its title
                // under it, rather than a bare grey plate.
                gpu::fill_rounded_rect(ctx, full, radius, super::design::color::surface_overlay());
                let (w, h) = (full.right, full.bottom);
                let icon_size = (w.min(h) * 0.35).clamp(24.0, scaled(96, dpi) as f32);
                let text_h = scaled(20, dpi) as f32;
                let top = (h - icon_size - text_h) / 2.0;
                let icon_rect = D2D_RECT_F {
                    left: (w - icon_size) / 2.0,
                    top,
                    right: (w + icon_size) / 2.0,
                    bottom: top + icon_size,
                };
                // Reuse the icon collected for the badge. A live preview
                // can fail mid-swipe, when shell lookups would block input.
                if let Some(hbm) = window.icon.and_then(|icon| icon_to_hbitmap(icon, icon_size as i32)) {
                    if let Some(bitmap) = gpu::bitmap_from_hbitmap(ctx, hbm) {
                        gpu::draw_bitmap_stretched(ctx, icon_rect, &bitmap);
                    }
                    // SAFETY: the upload copied the pixels from our owned bitmap.
                    unsafe { let _ = DeleteObject(hbm); }
                }
                let label = D2D_RECT_F { left: scaled(8, dpi) as f32, top: icon_rect.bottom + scaled(6, dpi) as f32, right: w - scaled(8, dpi) as f32, bottom: icon_rect.bottom + scaled(6, dpi) as f32 + text_h };
                gpu::draw_text_aligned(ctx, label, &window.title, super::design::color::text(), scaled(13, dpi) as f32, gpu::TextAlign::Center, true, "Segoe UI");
            }
        }
    });
}


/// Paints the dash onto its own full-window surface.
///
/// Full-window rather than a tight band so the drawing keeps the window
/// coordinates `dock_layout` already returns — the slide is then a pure
/// translation of the whole surface, with no coordinate rewriting and no
/// risk of clipping a magnified icon against a tight band's edge.
pub(crate) fn paint_dash(gpu: &OverviewGpuState, monitor: &str, ov: &super::overview::OverviewInstance) {
    let Some(surface) = gpu.dash.as_ref() else { return };

    let dpi = monitor_dpi(monitor);
    let dock_radius = scaled(super::dock::DOCK_CORNER_RADIUS, dpi) as f32;
    let thumb_radius = scaled(8, dpi) as f32;
    gpu::redraw(surface, |ctx: &ID2D1DeviceContext| {
        gpu::clear_transparent(ctx);
        if ov.dock_apps.is_empty() {
            return;
        }
        // The dash as drawn, wave and all. Hover and clicks are hit-tested
        // against this same geometry (`dock::dash_hit`), so the ring and
        // the click always land on the icon drawn under the pointer.
        let geo = super::dock::dash_geometry(monitor, &ov.dock_apps, &ov.dock_wave);
        super::glass::paint_dock(ctx, dpi, geo.bar, dock_radius);

        // GNOME/macOS-dash-style divider between the pinned section
        // (left) and the running-but-unpinned section (right), if
        // there's one to draw.
        if let Some(divider) = geo.divider {
            gpu::fill_rounded_rect(ctx, divider, 0.0, super::design::color::stroke());
        }

        let running_dot_radius = super::dock::dock_running_dot_radius(dpi);
        let running_dot_gap = scaled(super::dock::DOCK_RUNNING_DOT_GAP, dpi);
        for (i, app) in ov.dock_apps.iter().enumerate() {
            let (Some(&icon_rect), Some(&resting)) = (geo.icons.get(i), geo.resting.get(i)) else {
                continue;
            };
            if let Some(icon) = app.icon.as_ref() {
                icon.draw(ctx, icon_rect);
            }
            // One small dot per open window (capped — see
            // `running_dot_rects`), GNOME/macOS-dash-style — following
            // the icon sideways as the wave spreads the row, but staying
            // on the bar while the icon rises above it.
            super::dock::paint_count(&mut groveshell_ui_kit::canvas::D2DCanvas::new(ctx, dpi), icon_rect, app.windows.len(), dpi);
            let anchor = super::dock::dot_anchor(icon_rect, resting);
            for dot in super::dock::running_dot_rects(anchor, app.windows.len(), running_dot_radius, running_dot_gap) {
                gpu::fill_rounded_rect(ctx, rect_to_d2d(dot, 0, 0), running_dot_radius as f32, super::design::color::text());
            }
        }
        // The dock's own hover ring — whichever icon the pointer is on,
        // easing in the same way as the card/thumbnail glows, framing
        // the icon at its magnified size.
        if let Some((index, started)) = ov.dock_hover {
            if let Some(&icon_rect) = geo.icons.get(index) {
                let intensity = ease_out(progress_dur(started, WINDOW_HOVER_GLOW_DURATION)) as f32;
                if intensity > 0.001 {
                    gpu::stroke_rounded_rect(
                        ctx,
                        super::dock::ring_rect(icon_rect, dpi),
                        thumb_radius,
                        super::design::color::accent(),
                        intensity,
                        scaled(2, dpi) as f32,
                    );
                }
            }
        }
    });
}


/// Paints the workspace strip, but only when what it shows has changed.
///
/// Each miniature scales its own wallpaper, so a full repaint costs
/// ~52ms — and it used to run on every hover change, where neither the
/// page count nor the current page can possibly have moved. The window
/// outlines are part of what it shows, so they are read (a few cheap
/// queries per window) and hashed into the gate too.
pub(crate) fn paint_strip_if_changed(
    gpu: &OverviewGpuState,
    monitor: &str,
    page_count: usize,
    current: usize,
) {
    use std::hash::{Hash, Hasher};
    let outlines = super::overview::strip_outlines(monitor);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for page in &outlines {
        page.len().hash(&mut hasher);
        for (hwnd, r) in page {
            hwnd.hash(&mut hasher);
            super::thumbnails::can_preview(HWND(*hwnd as _)).hash(&mut hasher);
            (r.left, r.top, r.right, r.bottom).hash(&mut hasher);
        }
    }
    let key = (page_count, current, hasher.finish());
    if gpu.strip_state.get() == Some(key) {
        return;
    }
    gpu.strip_state.set(Some(key));
    paint_strip(gpu, monitor, page_count, current, &outlines);
}

/// Paints the backdrop once per overview window.
///
/// It is a full-window blurred wallpaper plus a scrim — 62ms a call,
/// measured — and the wallpaper does not change while the shell runs, so
/// repainting it on every rebuild of the pages was pure cost. Rebuilds
/// happen while the overview is open (a window appearing, a workspace
/// re-sync), which is what made it stutter under the pointer.
pub(crate) fn paint_backdrop_once(gpu: &OverviewGpuState) {
    if gpu.backdrop_painted.get() {
        return;
    }
    gpu.backdrop_painted.set(true);
    paint_backdrop(gpu);
}

/// Forgets what the cached-once surfaces were painted for, so the next
/// paint call actually redraws them.
///
/// Both gates above assume their input is fixed for the life of the
/// window, which holds for the wallpaper but not for settings the user
/// can change while the shell runs: `overview_blur` decides whether the
/// backdrop is a blurred wallpaper or a flat fill, and the accent colour
/// outlines the strip's current workspace. A live config reload or an
/// accent change has to call this, or the overview keeps showing the old
/// one until it is next recreated.
pub(crate) fn invalidate_cached_paints(gpu: &OverviewGpuState) {
    gpu.backdrop_painted.set(false);
    gpu.strip_state.set(None);
}

/// Paints the workspace thumbnail strip: one wallpaper-filled miniature
/// per workspace, each with a plain grey box where every one of its
/// windows sits (`outlines`, from `overview::strip_outlines`), and the
/// current one outlined in the accent colour.
///
/// Full-window surface for the same reason the dash has one — the slide
/// stays a pure translation.
pub(crate) fn paint_strip(
    gpu: &OverviewGpuState,
    monitor: &str,
    page_count: usize,
    current: usize,
    outlines: &[Vec<(isize, RECT)>],
) {
    let Some(surface) = gpu.strip.as_ref() else { return };
    let Some(input) = super::overview::layout_input(monitor) else { return };
    let layout = super::overview_layout::layout_for_state(
        super::overview_layout::ControlsState::WindowPicker,
        &input,
    );
    let slots = super::overview_layout::strip_slots(layout.strip, page_count, input.monitor_aspect);
    let dpi = input.dpi;
    let radius = scaled(4, dpi) as f32;
    let outline_radius = scaled(2, dpi) as f32;
    let mut live = Vec::new();

    gpu::redraw(surface, |ctx: &ID2D1DeviceContext| {
        gpu::clear_transparent(ctx);
        for (page, slot) in slots.iter().enumerate() {
            let r = D2D_RECT_F {
                left: slot.left as f32,
                top: slot.top as f32,
                right: slot.right as f32,
                bottom: slot.bottom as f32,
            };
            let rect = RECT {
                left: slot.left.round() as i32,
                top: slot.top.round() as i32,
                right: slot.right.round() as i32,
                bottom: slot.bottom.round() as i32,
            };
            // `wallpaper_hbitmap_for` deliberately serves only the card's
            // exact size; a strip miniature needs its own small scale, which
            // is what `backdrop_small_wallpaper` already produces.
            let mut drew = false;
            let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
            if let Some(wallpaper) = super::overview::backdrop_small_wallpaper(w, h) {
                if let Some(bitmap) = gpu::bitmap_from_hbitmap(ctx, wallpaper) {
                    gpu::draw_rounded_bitmap(ctx, r, radius, &bitmap);
                    drew = true;
                }
            }
            if !drew {
                gpu::fill_rounded_rect(ctx, r, radius, super::design::color::surface_overlay());
            }
            // Bottom window first, so the boxes stack as the windows do.
            // Near-opaque so a box hides the one beneath it rather than
            // blending into a muddle where windows overlap.
            for &(source, window) in outlines.get(page).map(Vec::as_slice).unwrap_or(&[]) {
                let window = RectF::new(
                    window.left as f64,
                    window.top as f64,
                    window.right as f64,
                    window.bottom as f64,
                );
                let Some(o) = super::overview_layout::strip_outline(window, input.monitor, *slot) else {
                    continue;
                };
                let o = D2D_RECT_F {
                    left: o.left as f32,
                    top: o.top as f32,
                    right: o.right as f32,
                    bottom: o.bottom as f32,
                };
                let hwnd = HWND(source as _);
                let dest = super::dock::round_rect(o);
                if super::thumbnails::can_preview(hwnd) {
                    if dest.right > dest.left && dest.bottom > dest.top {
                        live.push((hwnd, dest, None));
                    }
                } else if let Some(bitmap) = super::overview::slot_scaled_snapshot(
                    source, dest.right - dest.left, dest.bottom - dest.top,
                ).and_then(|h| gpu::bitmap_from_hbitmap(ctx, HBITMAP(h as _))) {
                    gpu::draw_rounded_bitmap(ctx, o, outline_radius, &bitmap);
                    continue;
                }
                gpu::fill_rounded_rect_alpha(ctx, o, outline_radius, 0x00C8C8C8, 0.9);
                gpu::stroke_rounded_rect(ctx, o, outline_radius, 0x00000000, 0.35, 1.0);
            }
            if page == current {
                gpu::stroke_rounded_rect(ctx, r, radius, super::design::color::accent(), 1.0, 2.0);
            }
        }
    });
    gpu.strip_live.replace(live);
    if let Some(owner) = super::state::STATE.with(|s| {
        let state = s.borrow();
        let ov = state.as_ref()?.overviews.get(monitor)?;
        (ov.adjustment.value() >= 1.0).then_some(ov.hwnd)
    }) {
        super::thumbnails::sync_strip(owner, &gpu.strip_live.borrow());
    }
}

/// Applies this tick's carousel position/zoom to every card visual —
/// the GPU-path replacement for `repaint_overview`'s full redraw.
/// `card_layout`/`displayed_rect`/`zoom_rect` are the exact same pure
/// functions `paint_overview` already used; only what happens with
/// their result changes (a transform instead of a redraw).
pub(crate) fn update_transforms(
    overview_hwnd: HWND,
    gpu_state: &OverviewGpuState,
    monitor: &str,
    carousel_offset: f64,
    progress: f64,
    thumbs: &[ThumbAnim],
    // The dragged window and where its ghost is right now, from
    // `OverviewInstance::ghost`. The live preview of that window is
    // moved to this rect instead of its grid slot, so what follows the
    // cursor is the actual window rather than a still of it.
    ghost: Option<(isize, RectF)>,
) {
    let Some(input) = super::overview::layout_input(monitor) else {
        // Monitor vanished mid-frame (hotplug race). Skip the frame
        // rather than transform against a layout we cannot measure.
        return;
    };
    let layout = layout_for_progress(progress, &input);
    let picker_card = super::overview_layout::layout_for_state(
        super::overview_layout::ControlsState::WindowPicker,
        &input,
    )
    .card;
    // Live previews ride on the same rects the snapshots are transformed
    // into, so a preview tracks the flight frame for frame. Collected
    // here and handed to DWM once at the end.
    let mut live: Vec<(HWND, RECT, Option<RECT>)> = Vec::new();
    let mut visible = Vec::with_capacity(thumbs.len());

    for card_visual in &gpu_state.cards {
        let dx = (card_visual.page as f64 - carousel_offset) * layout.pitch;
        // GNOME shrinks the off-centre workspaces slightly
        // (`WORKSPACE_INACTIVE_SCALE`, `workspacesView.js:25`) so the
        // focused one reads as the subject.
        let focus = 1.0 - (card_visual.page as f64 - carousel_offset).abs().min(1.0);
        let scale = lerp(super::overview_layout::WORKSPACE_INACTIVE_SCALE, 1.0, focus);

        // One affine for this page: shift by the carousel, then shrink
        // about the shifted card's centre. The card and every preview on
        // it go through *the same* mapping, which is what keeps a
        // preview glued to its card. Previews are parented to the root
        // rather than to the card precisely so this is applied once
        // instead of composing with the card's own transform — composing
        // them was what put every preview back at its real screen rect.
        let shifted = offset_rect(layout.card, dx, 0.0);
        let (ccx, ccy) = shifted.center();
        let apply = |r: RectF| {
            let o = offset_rect(r, dx, 0.0);
            RectF::new(
                ccx + (o.left - ccx) * scale,
                ccy + (o.top - ccy) * scale,
                ccx + (o.right - ccx) * scale,
                ccy + (o.bottom - ccy) * scale,
            )
        };

        let card_target = apply(layout.card);
        // SAFETY: the visual outlives `gpu_state`; `SetTransform2` takes
        // a matrix pointer valid for this synchronous call.
        unsafe {
            let _ = card_visual
                .surface
                .visual()
                .SetTransform2(&surface_transform(card_visual.natural, card_target));
        }
        // Corners round off as the card shrinks. The clip is in the
        // visual's own coordinates and scales with it, so the radius is
        // divided back out.
        let card_scale = if card_visual.natural.width() > 0.0 {
            card_target.width() / card_visual.natural.width()
        } else {
            1.0
        };
        gpu::set_rounded_clip(
            &card_visual.surface,
            D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: card_visual.natural.width() as f32,
                bottom: card_visual.natural.height() as f32,
            },
            (layout.card_radius / card_scale.max(1e-6)) as f32,
        );
        if gpu_state.card_glow_page.get() == Some(card_visual.page) {
            if let Some(glow) = gpu_state.card_glow.borrow().as_ref() {
                let natural = RectF::new(0.0, 0.0, glow.width() as f64, glow.height() as f64);
                // SAFETY: as above.
                unsafe {
                    let _ = glow.visual().SetTransform2(&surface_transform(natural, card_target));
                }
            }
        }

        for th in thumbs.iter().filter(|t| t.page == card_visual.page) {
            let hwnd = th.hwnd.0 as isize;
            let Some(visual) = gpu_state
                .thumbs
                .iter()
                .find(|tv| tv.hwnd == hwnd && tv.page == card_visual.page)
            else {
                continue;
            };
            // `th.rect` is the preview's grid slot, in the same
            // coordinate space as `layout.card` — `card_layout` and
            // `overview_layout` are one system now, so hit-testing and
            // rendering cannot disagree.
            let home = th.home.map(to_rect_f);
            let flown = match home {
                Some(_) => thumb_rect(home, to_rect_f(th.rect), progress),
                // Nowhere to fly from: it stays on the card and fades in.
                None => ride_card(to_rect_f(th.rect), picker_card, layout.card),
            };
            // A dragged window is held by the cursor, not laid out in
            // the grid, so it skips the carousel/zoom mapping that puts
            // previews on their card — the ghost rect is already in
            // screen coordinates.
            let dragged = ghost.filter(|(h, _)| *h == hwnd).map(|(_, r)| r);
            let tgt = match dragged {
                Some(ghost_rect) => ghost_rect,
                None => apply(flown),
            };
            // SAFETY: as above.
            unsafe {
                let _ = visual
                    .surface
                    .visual()
                    .SetTransform2(&surface_transform(visual.natural, tgt));
            }
            gpu::set_opacity_uncommitted(&visual.surface, thumb_alpha(home, progress) as f32);

            if tgt.right > 0.0 && tgt.bottom > 0.0 && tgt.left < input.monitor.right
                && tgt.top < input.monitor.bottom && tgt.width() > 0.0 && tgt.height() > 0.0
            {
                visible.push((visual, th));
                // Inset by the hover ring's width. DWM composites a live
                // thumbnail above *all* of this window's own content, so
                // anything we draw inside the preview's bounds is hidden
                // by it — which is why the hover ring never appeared on
                // any window that was not minimized. Leaving this margin
                // is what gives the ring somewhere to show.
                //
                // The margin grows with progress: on the desktop the
                // preview has to cover its window exactly.
                let at_rest = scaled(HOVER_RING_DP, input.dpi) as f64;
                let inset = if dragged.is_some() { at_rest } else { live_inset(at_rest, progress) };
                live.push((
                    th.hwnd,
                    RECT {
                        left: (tgt.left + inset).round() as i32,
                        top: (tgt.top + inset).round() as i32,
                        right: (tgt.right - inset).round() as i32,
                        bottom: (tgt.bottom - inset).round() as i32,
                    },
                    th.source,
                ));
            }
        }
    }

    // Dash and strip slide on the same number. Both are `None` until
    // their own tasks create them.
    if let Some(dash) = &gpu_state.dash {
        // The surface was painted with the dash at its window-picker
        // position, so the slide is the offset from there to wherever the
        // adjustment currently puts it — a pure translation.
        let picker = super::overview_layout::layout_for_state(
            super::overview_layout::ControlsState::WindowPicker,
            &input,
        );
        let dy = layout.dash.top - picker.dash.top;
        let target = offset_rect(gpu_state.dash_natural, 0.0, dy);
        // SAFETY: as above.
        unsafe {
            let _ = dash.visual().SetTransform2(&surface_transform(gpu_state.dash_natural, target));
        }
    }
    if let Some(strip) = &gpu_state.strip {
        // Same arrangement as the dash: painted at its window-picker
        // position, slid by the offset to wherever the adjustment puts it.
        let picker = super::overview_layout::layout_for_state(
            super::overview_layout::ControlsState::WindowPicker,
            &input,
        );
        let dy = layout.strip.top - picker.strip.top;
        let target = offset_rect(gpu_state.strip_natural, 0.0, dy);
        // SAFETY: as above.
        unsafe {
            let _ = strip.visual().SetTransform2(&surface_transform(gpu_state.strip_natural, target));
        }
        gpu::set_opacity_uncommitted(strip, layout.strip_alpha as f32);
    }
    // The search field and whatever else the chrome holds arrive with
    // the rest of the furniture instead of standing over the desktop
    // from the first frame.
    gpu::set_opacity_uncommitted(&gpu_state.chrome, layout.search_alpha as f32);
    // Opaque for as long as it is on screen, never faded. The one
    // exception is the moment before it is revealed, when only the live
    // previews show.
    gpu::set_opacity_uncommitted(&gpu_state.root, if gpu_state.revealed.get() { 1.0 } else { 0.0 });

    // DWM composites these above this window's own content, so the
    // painted snapshot stays underneath as the base layer and shows
    // through for anything DWM will not register (a window parked on
    // another workspace has no live contents).
    //
    // This used to be driven from `paint_overview`, the GDI painter.
    // Enabling the DirectComposition renderer took that function out of
    // the frame path, which silently turned every preview into a frozen
    // still — the renderer fix and this call belong together.
    let registered = super::thumbnails::sync(overview_hwnd, &live);
    // A live plate is safe only when DWM accepted this frame's rectangle.
    // Swap to the saved frame even if the workspace rebuild is deferred.
    for (visual, th) in visible {
        let source = preview_source(registered.contains(&visual.hwnd),
            super::overview::window_snapshot(visual.hwnd).is_some());
        if visual.painted.get() != Some(source) {
            paint_thumb(visual, th, source);
        }
    }
    // Keep the moving strip on its backing image until it lands. Native
    // thumbnails are above the visual tree and cannot inherit its opacity.
    if progress >= 1.0 {
        super::thumbnails::sync_strip(overview_hwnd, &gpu_state.strip_live.borrow());
    } else {
        super::thumbnails::sync_strip(overview_hwnd, &[]);
    }
    gpu::commit();
}

fn rect_f_to_d2d(r: RectF) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left as f32,
        top: r.top as f32,
        right: r.right as f32,
        bottom: r.bottom as f32,
    }
}

fn rect_to_d2d(r: RECT, origin_x: i32, origin_y: i32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: (r.left - origin_x) as f32,
        top: (r.top - origin_y) as f32,
        right: (r.right - origin_x) as f32,
        bottom: (r.bottom - origin_y) as f32,
    }
}

/// Renders an `HICON` to a small premultiplied-BGRA `HBITMAP` so it can
/// go through the same WIC bridge as window thumbnails and the wallpaper
/// — icons have no separate Direct2D-native path.
///
/// Uses a zeroed 32-bit top-down DIB section rather than a
/// `CreateCompatibleBitmap`: a compatible bitmap has no alpha channel, so
/// the icon's transparent areas came out as the DC's uninitialised gray
/// and the WIC bridge (told the source is premultiplied) then drew every
/// icon as an opaque gray square — the dock's "gray background behind the
/// icons". Drawing `DI_NORMAL` onto a transparent 32-bit DIB alpha-blends
/// a modern icon straight to premultiplied BGRA, which is exactly what
/// `bitmap_from_hbitmap` expects, so the icon reads as true transparent
/// art and only the icon (never a plate) rides the magnification wave.
pub(crate) fn icon_to_hbitmap(icon: HICON, size: i32) -> Option<HBITMAP> {
    let size = size.max(1);
    // SAFETY: standard create-select-draw-restore GDI sequence on locally
    // created handles. The DIB's pixel buffer (`bits`) stays valid for as
    // long as `bitmap` is alive, and we only touch it while `bitmap` is
    // selected out of `mem` and before handing ownership to the caller.
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size, // negative => top-down (row 0 at the top)
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        ReleaseDC(None, screen);
        let Some(bitmap) = bitmap else {
            let _ = DeleteDC(mem);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(mem);
            return None;
        }

        let previous = SelectObject(mem, bitmap);
        // The DIB starts fully transparent (zeroed). `DI_NORMAL`
        // alpha-blends the icon; a modern 32-bit icon writes its own
        // premultiplied per-pixel alpha here.
        let ok = DrawIconEx(mem, 0, 0, icon, size, size, 0, None, DI_NORMAL).is_ok();
        let _ = GdiFlush(); // flush GDI writes before reading the bits back
        SelectObject(mem, previous);
        let _ = DeleteDC(mem);
        if !ok {
            let _ = DeleteObject(bitmap);
            return None;
        }

        // Legacy icons carry a 1-bit AND mask instead of an alpha channel,
        // so `DI_NORMAL` leaves alpha zero everywhere (the icon would be
        // fully transparent). Detect that and treat every painted pixel as
        // opaque so such icons still show. Modern 32-bit icons never take
        // this branch.
        let count = (size as usize) * (size as usize);
        let px = std::slice::from_raw_parts_mut(bits as *mut [u8; 4], count);
        if !px.iter().any(|p| p[3] != 0) {
            for p in px.iter_mut() {
                if p[0] != 0 || p[1] != 0 || p[2] != 0 {
                    p[3] = 0xFF;
                }
            }
        }
        Some(bitmap)
    }
}

/// Paints the picture every card shows: the desktop as it looks with no
/// windows on it, wallpaper and icons, at the monitor's own size.
///
/// Uploaded only when the capture has changed (see `desktop_capture`). With no capture yet, the wallpaper
/// stretched to the monitor stands in; that is not pixel-exact for every
/// wallpaper fit, so the first frame can differ from the desktop until a
/// capture arrives.
pub(crate) fn paint_desktop_if_changed(gpu: &OverviewGpuState, monitor: &str) {
    let Some(surface) = gpu.desktop.as_ref() else { return };
    let (w, h) = (surface.width(), surface.height());
    let newest = super::desktop_capture::generation();
    let painted = gpu.desktop_generation.get();
    if painted == Some(newest) {
        return;
    }
    let pixels = super::desktop_capture::pixels(monitor, w, h);
    if pixels.is_none() {
        // Nothing to paint from: no capture yet, or this surface is
        // newer than the last one (a monitor that has just appeared).
        super::request_desktop_capture();
        if painted.is_some() {
            // Whatever it shows now is better than the stand-in.
            return;
        }
    }
    gpu.desktop_generation.set(Some(if pixels.is_some() { newest } else { 0 }));
    let full = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
    gpu::redraw(surface, |ctx: &ID2D1DeviceContext| {
        gpu::fill_rect(ctx, full, 0x00302010);
        if let Some(pixels) = pixels.as_ref() {
            if let Some(bitmap) = gpu::bitmap_from_bgra_sized(ctx, pixels, w, h) {
                gpu::draw_bitmap_stretched(ctx, full, &bitmap);
                return;
            }
        }
        if let Some(wallpaper) = super::overview::wallpaper_hbitmap_sized(w, h) {
            if let Some(bitmap) = gpu::bitmap_from_hbitmap(ctx, wallpaper) {
                gpu::draw_bitmap_stretched(ctx, full, &bitmap);
            }
        }
    });
}

pub(crate) fn paint_backdrop(gpu: &OverviewGpuState) {
    let (w, h) = (gpu.root.width().max(1), gpu.root.height().max(1));
    let full = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
    let blur = super::state::overview_blur();

    gpu::redraw(&gpu.root, |ctx: &ID2D1DeviceContext| {
        // Without a redirection bitmap there is no opaque GDI surface
        // underneath, so anything not drawn here keeps whatever this
        // surface last held. Clearing first is what makes every
        // subsequent alpha fill composite against the desktop rather
        // than against the previous frame.
        gpu::clear_transparent(ctx);
        if blur {
            // Downscale target: small enough for a heavy, even blur, but
            // not so small the wallpaper loses all sense of place. ~1/22
            // of the screen width, clamped, with height carrying the
            // screen's aspect so the upscale doesn't distort it.
            let small_w = (w / 22).clamp(24, 90);
            let small_h = ((small_w as i64 * h as i64) / w as i64).max(1) as i32;
            let mut drew_wallpaper = false;
            if let Some(hbitmap) = super::overview::backdrop_small_wallpaper(small_w, small_h) {
                if let Some(bitmap) = gpu::bitmap_from_hbitmap(ctx, hbitmap) {
                    gpu::draw_bitmap_stretched(ctx, full, &bitmap);
                    drew_wallpaper = true;
                }
            }
            if !drew_wallpaper {
                gpu::fill_rect(ctx, full, 0x0014_1418);
            }
            // Translucent scrim to darken and unify — keeps the bright
            // workspace cards and the "Type to search" chrome readable
            // over any wallpaper, and gives the overview its focused,
            // recessed feel.
            gpu::fill_rect_alpha(ctx, full, 0x0000_0000, super::overview_layout::BACKDROP_DIM_MAX);
        } else {
            // Blur off: a clean, solid dark backdrop.
            gpu::fill_rect(ctx, full, 0x0014_1418);
        }
    });
}

/// Paints the chrome: the search panel and the drag ghost.
///
/// It deliberately does **not** repaint the backdrop any more. The
/// backdrop is a full-window blurred wallpaper plus a scrim — 57ms a
/// call, measured — and it does not change while the overview is up, yet
/// this ran on every hover change. Call `paint_backdrop` when the
/// overview is built instead.
pub(crate) fn paint_root(gpu: &OverviewGpuState, monitor: &str, ov: &super::overview::OverviewInstance) {
    let dpi = monitor_dpi(monitor);
    // Shared corner radius for the search panel and the drag ghost.
    let thumb_radius = scaled(8, dpi) as f32;

    let layout = super::search::panel::panel_layout(monitor, &ov.search);
    if let Some(layer) = &gpu.scrim {
        let color = super::design::color::surface_base();
        if gpu.scrim_color.replace(Some(color)) != Some(color) {
            gpu::redraw(layer, |ctx| gpu::fill_rect(ctx, D2D_RECT_F { left: 0., top: 0., right: 8., bottom: 8. }, color));
        }
        let target = RectF::new(0., layout.panel.top as f64, gpu.chrome.width() as f64, gpu.chrome.height() as f64);
        let transform = surface_transform(RectF::new(0., 0., 8., 8.), target);
        // SAFETY: the visual and transform are live for this call.
        unsafe { let _ = layer.visual().SetTransform2(&transform); }
        gpu::set_opacity_uncommitted(layer, ov.search_dim.value() as f32 * 0.94);
    }
    gpu::redraw(&gpu.chrome, |ctx: &ID2D1DeviceContext| {
        // Nothing else clears this surface, and it is drawn on every
        // frame of a drag at a rect that moves with the cursor. Without
        // this, each frame's ghost stayed where it was painted and the
        // drag left a trail of them across the overview.
        gpu::clear_transparent(ctx);

        // The dash lives on its own visual now (see `paint_dash`) so it
        // can slide on the adjustment without repainting this surface.

        // While a query is typed the panel replaces the workspaces: a
        // near-opaque scrim hides the cards, previews and dash beneath.
        if gpu.scrim.is_none() && ov.search.is_active() {
            let full = D2D_RECT_F { left: 0.0, top: layout.panel.top as f32, right: gpu.chrome.width() as f32, bottom: gpu.chrome.height() as f32 };
            gpu::fill_rect_alpha(ctx, full, super::design::color::surface_base(), 0.94);
        }
        super::search::panel::paint_panel(ctx, &layout, &ov.search, dpi);

        if let Some(page) = ov.window_drag.as_ref().and_then(|d| d.hover_page.filter(|p| *p != d.from_page)) {
            if let Some(input) = super::overview::layout_input(monitor) {
                let picker = super::overview_layout::layout_for_progress(1., &input);
                let slots = super::overview_layout::strip_slots(picker.strip, super::overview::strip_pages(monitor).0, input.monitor_aspect);
                if let Some(slot) = slots.get(page) {
                    let mut r = rect_f_to_d2d(*slot);
                    let pad = scaled(3, dpi) as f32;
                    r.left -= pad;
                    r.right += pad;
                    r.top -= pad;
                    r.bottom += pad;
                    gpu::stroke_rounded_rect(ctx, r, pad, super::design::color::accent(), 1., pad);
                }
            }
        }

        // The ghost: the window the user is holding. Where DWM can
        // preview the source live, the ghost *is* that live preview,
        // positioned by `update_transforms` — it composites above this
        // surface, so drawing a still here too would only sit behind it.
        //
        // This still is the fallback for the windows DWM will not
        // preview: parked on another workspace, or minimized. Those are
        // exactly the ones that have a park-time capture to draw.
        if let Some((ghost_hwnd, rect)) = ov.ghost() {
            let previewable =
                super::thumbnails::can_preview(HWND(ghost_hwnd as *mut c_void));
            if !previewable {
                let (gw, gh) = (rect.width().round() as i32, rect.height().round() as i32);
                if let Some(scaled_handle) =
                    super::overview::slot_scaled_snapshot(ghost_hwnd, gw, gh)
                {
                    if let Some(bitmap) =
                        gpu::bitmap_from_hbitmap(ctx, HBITMAP(scaled_handle as *mut c_void))
                    {
                        gpu::draw_rounded_bitmap(ctx, rect_f_to_d2d(rect), thumb_radius, &bitmap);
                    }
                }
            }
        }

        if let Some(drag) = ov.dock_drag.as_ref() {
            if let Some(icon) = drag.icon.as_ref() {
                let size = scaled(40, dpi);
                let rect = D2D_RECT_F {
                    left: (drag.cur_x - size / 2) as f32,
                    top: (drag.cur_y - size / 2) as f32,
                    right: (drag.cur_x + size / 2) as f32,
                    bottom: (drag.cur_y + size / 2) as f32,
                };
                icon.draw(ctx, rect);
            }
        }
    });
}

#[cfg(test)]
mod preview_source_tests {
    use super::*;

    #[test]
    fn an_on_screen_window_with_a_capture_shows_it() {
        assert_eq!(preview_source(false, true), PreviewSource::Snapshot);
    }

    /// A minimized window's capture is the picture kept from before it
    /// was minimized (`last_seen`); a minimized window is never captured
    /// itself, because that capture would be blank.
    #[test]
    fn a_minimized_window_shows_the_picture_kept_from_before() {
        assert_eq!(preview_source(false, true), PreviewSource::Snapshot);
    }

    #[test]
    fn no_capture_means_the_title_whatever_the_window_is_doing() {
        assert_eq!(preview_source(false, false), PreviewSource::TitleChip);
    }

    /// File Explorer's title bar is Mica, so its live thumbnail is
    /// translucent there. With a park-time capture underneath, "This PC"
    /// read twice, a few pixels apart.
    #[test]
    fn a_live_window_gets_a_plain_plate_even_when_a_capture_exists() {
        assert_eq!(preview_source(true, true), PreviewSource::Backing);
        assert_eq!(preview_source(true, false), PreviewSource::Backing);
    }
}

#[cfg(test)]
mod reuse_tests {
    use super::*;

    #[test]
    fn a_matching_entry_is_taken_out_of_the_pool() {
        let mut pool = vec![(1usize, 100, 50), (2, 200, 60)];
        let got = take_reusable(&mut pool, |e| e.0 == 2, |e| (e.1, e.2) == (200, 60));
        assert_eq!(got, Some((2, 200, 60)));
        assert_eq!(pool, vec![(1, 100, 50)], "the taken entry is gone");
    }

    /// The bug this exists to prevent: an entry whose key matches but
    /// whose size does not must stay in the pool, so the caller still
    /// detaches it. Removing it first and then rejecting it dropped it
    /// on the floor — the composition visual was never detached, so it
    /// kept compositing frozen content for the rest of the session.
    #[test]
    fn a_key_match_with_a_stale_size_is_left_in_the_pool_to_be_detached() {
        let mut pool = vec![(1usize, 100, 50)];
        let got = take_reusable(&mut pool, |e| e.0 == 1, |e| (e.1, e.2) == (999, 999));
        assert_eq!(got, None);
        assert_eq!(pool, vec![(1, 100, 50)], "must remain for the caller to detach");
    }

    #[test]
    fn no_key_match_leaves_the_pool_untouched() {
        let mut pool = vec![(1usize, 100, 50)];
        let got = take_reusable(&mut pool, |e| e.0 == 7, |_| true);
        assert_eq!(got, None);
        assert_eq!(pool, vec![(1, 100, 50)]);
    }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    #[test]
    fn a_surface_transform_maps_its_natural_rect_onto_the_target_rect() {
        let natural = RectF::new(0.0, 0.0, 200.0, 100.0);
        let target = RectF::new(50.0, 25.0, 450.0, 325.0);
        let m = surface_transform(natural, target);
        assert!((m.M11 - 2.0).abs() < 1e-6, "x scale");
        assert!((m.M22 - 3.0).abs() < 1e-6, "y scale");
        assert!((m.M31 - 50.0).abs() < 1e-6, "x offset");
        assert!((m.M32 - 25.0).abs() < 1e-6, "y offset");
    }

    #[test]
    fn a_degenerate_natural_rect_does_not_produce_a_nan_transform() {
        let m = surface_transform(RectF::new(0.0, 0.0, 0.0, 0.0), RectF::new(0.0, 0.0, 10.0, 10.0));
        assert!(m.M11.is_finite() && m.M22.is_finite());
    }

    #[test]
    fn offsetting_moves_every_edge_by_the_same_delta() {
        let r = offset_rect(RectF::new(10.0, 20.0, 30.0, 40.0), 5.0, -5.0);
        assert_eq!(r, RectF::new(15.0, 15.0, 35.0, 35.0));
    }

    #[test]
    fn converting_a_win32_rect_preserves_every_edge() {
        let r = to_rect_f(RECT { left: 1, top: 2, right: 3, bottom: 4 });
        assert_eq!(r, RectF::new(1.0, 2.0, 3.0, 4.0));
    }
}

#[cfg(test)]
mod style_tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    #[test]
    fn translucent_style_drops_the_redirection_bitmap_and_layering() {
        let style = overview_ex_style(true);
        assert_eq!(style & WS_EX_NOREDIRECTIONBITMAP, WS_EX_NOREDIRECTIONBITMAP);
        assert_eq!(style & WS_EX_LAYERED, Default::default());
        assert_eq!(style & WS_EX_TOPMOST, WS_EX_TOPMOST);
        assert_eq!(style & WS_EX_TOOLWINDOW, WS_EX_TOOLWINDOW);
    }

    #[test]
    fn opaque_style_keeps_layering_for_the_gdi_fade() {
        let style = overview_ex_style(false);
        assert_eq!(style & WS_EX_LAYERED, WS_EX_LAYERED);
        assert_eq!(style & WS_EX_NOREDIRECTIONBITMAP, Default::default());
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        GetDC, GetDIBits, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};

    /// Reads back the produced bitmap's pixels and asserts the icon fix
    /// yields a real alpha channel: transparent corners (the system app
    /// icon has empty corners) and opaque art. Guards against a regression
    /// back to the alpha-less `CreateCompatibleBitmap` that drew every icon
    /// as an opaque gray square.
    #[test]
    fn icon_to_hbitmap_produces_transparent_and_opaque_pixels() {
        let size = 32i32;
        // SAFETY: `IDI_APPLICATION` is a stock system icon always present;
        // the read-back sequence uses locally-owned handles.
        unsafe {
            let icon = LoadIconW(None, IDI_APPLICATION).expect("stock app icon");
            let hbmp = super::icon_to_hbitmap(icon, size).expect("icon_to_hbitmap");

            let mut buf = vec![0u8; (size * size * 4) as usize];
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size,
                    biHeight: -size,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0 as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let screen = GetDC(None);
            let scanned = GetDIBits(
                screen,
                hbmp,
                0,
                size as u32,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut info,
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, screen);
            let _ = DeleteObject(hbmp);
            assert!(scanned > 0, "GetDIBits should read scanlines");

            let has_transparent = buf.chunks_exact(4).any(|p| p[3] == 0);
            let has_opaque = buf.chunks_exact(4).any(|p| p[3] == 0xFF);
            assert!(has_transparent, "icon must have transparent pixels (empty corners)");
            assert!(has_opaque, "icon must have opaque pixels (the art)");
        }
    }
}
