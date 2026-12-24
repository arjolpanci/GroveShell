//! Live window previews in the overview, via DWM thumbnails.
//!
//! The overview used to show `PrintWindow` captures: a still image taken
//! when Activities opened, which then sat frozen while the real window
//! carried on playing video, scrolling, or redrawing. `DwmRegisterThumbnail`
//! asks DWM to composite the *live* contents of a source window into a
//! rectangle of a destination window instead, which is what the Windows
//! and GNOME overviews both do.
//!
//! Two things shape how this is used:
//!
//! - **DWM draws thumbnails above the destination window's own content.**
//!   There is no z-ordering with what the overview paints, and no way to
//!   clip one to a rounded rect. So the painted snapshot stays underneath
//!   as the base layer, and a live thumbnail is laid over it where one is
//!   possible. Nothing flashes empty if a thumbnail cannot be registered.
//!
//! - Parked windows can retain WS_VISIBLE far below the monitor, even
//!   after a browser stops presenting video. Use their park-time image.
//!
//! Registrations are keyed by destination window, because each monitor has
//! its own overview and the same source window must never be registered
//! into two destinations at once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, IsIconic, IsWindowVisible};

thread_local! {
    /// destination window -> `(source window, live registration)`, in
    /// the order they were registered. DWM stacks thumbnails in that
    /// order, later ones on top, and offers no way to restack them.
    static REGISTRY: RefCell<HashMap<(isize, bool), Registrations>> =
        RefCell::new(HashMap::new());
}

#[derive(Default)]
struct Registrations {
    hidden: bool,
    /// `(source window, registration)`, bottom first.
    live: Vec<(isize, isize)>,
    /// Registrations replaced to restack them, still drawing under their
    /// replacements until the instant given; see [`RESTACK_OVERLAP`].
    retiring: Vec<(isize, isize, Instant)>,
}

/// A source can be visible to Win32 yet no longer produce compositor frames.
pub(crate) fn can_preview(source: HWND) -> bool {
    let mut bounds = RECT::default();
    // SAFETY: local output storage. A vanished source fails closed.
    unsafe {
        previewable(IsWindowVisible(source).as_bool(), IsIconic(source).as_bool())
            && GetWindowRect(source, &mut bounds).is_ok() && usable_source(bounds)
    }
}

fn previewable(visible: bool, iconic: bool) -> bool {
    visible && !iconic
}

fn usable_source(bounds: RECT) -> bool {
    bounds.left < bounds.right && bounds.top < bounds.bottom
        && !groveshell_common::recovery::is_parked(bounds)
}

// Keep the source crop proportional when a carousel page crosses the
// client boundary. An empty destination must retire its old registration.
fn placement(rect: RECT, part: Option<RECT>, client: RECT) -> Option<(RECT, Option<RECT>)> {
    let visible = RECT {
        left: rect.left.max(client.left), top: rect.top.max(client.top),
        right: rect.right.min(client.right), bottom: rect.bottom.min(client.bottom),
    };
    if visible.left >= visible.right || visible.top >= visible.bottom { return None; }
    // Without an explicit source crop DWM owns the full-window mapping.
    let Some(src) = part else { return Some((rect, None)); };
    let map = |p: i32, a: i32, b: i32, start: i32, end: i32| {
        start + ((p - a) as f64 * (end - start) as f64 / (b - a) as f64).round() as i32
    };
    let x = |p| map(p, rect.left, rect.right, src.left, src.right);
    let y = |p| map(p, rect.top, rect.bottom, src.top, src.bottom);
    let crop = RECT { left: x(visible.left), top: y(visible.top), right: x(visible.right), bottom: y(visible.bottom) };
    (crop.left < crop.right && crop.top < crop.bottom).then_some((visible, Some(crop)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_on_screen_window_can_be_previewed_live() {
        assert!(previewable(true, false));
    }

    #[test]
    fn a_minimized_window_cannot_even_though_it_reports_visible() {
        // Measured: a minimized Firefox reports visible=true, iconic=true
        // and rect 314x50 at -32000,-32000.
        assert!(!previewable(true, true));
    }

    #[test]
    fn a_hidden_window_cannot() {
        assert!(!previewable(false, false));
        assert!(!previewable(false, true));
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT { left:x, top:y, right:x+w, bottom:y+h }
    }

    #[test]
    fn parked_video_must_not_cover_the_saved_frame() {
        let home = rect(-1920, -8, 1936, 1080);
        let parked = rect(-1920, groveshell_common::recovery::WINDOW_PARK_DY - 8, 1936, 1080);
        assert!(usable_source(home));
        assert!(!usable_source(parked));
        assert!(usable_source(crate::imp::workspaces::unparked_rect(parked)));
        assert!(!usable_source(RECT::default()));
        assert!(!can_preview(HWND::default()));
    }

    #[test]
    fn carousel_edges_clip_the_matching_part_of_the_video_in_both_directions() {
        let client = rect(0,0,800,600);
        let source = Some(rect(8,0,1200,900));
        for (x, expected) in [(-200,408),(600,8),(-200,408),(0,8)] {
            let (dst, crop) = placement(rect(x,20,600,450),source,client).unwrap();
            let crop = crop.unwrap();
            assert_eq!(crop.left, expected);
            assert_eq!(crop.right-crop.left, 2*(dst.right-dst.left));
            assert!(dst.left>=0 && dst.right<=client.right);
        }
        assert!(placement(rect(-600,10,600,450),source,client).is_none());
        assert!(placement(rect(800,10,600,450),None,client).is_none());
        assert!(placement(rect(300,10,0,450),source,client).is_none());
    }
}

/// How many of the registered previews, bottom first, can stay as they
/// are when `wanted` is asked for. Sources in `registered` that `wanted`
/// no longer has do not count: they are about to be dropped. Everything
/// in `wanted` past the returned length has to be registered (again) in
/// order, because DWM only ever puts a new registration on top.
pub(crate) fn kept_prefix(registered: &[isize], wanted: &[isize]) -> usize {
    registered
        .iter()
        .filter(|r| wanted.contains(r))
        .zip(wanted)
        .take_while(|(r, w)| r == w)
        .count()
}

/// How long a registration that was replaced to restack it stays alive
/// underneath its replacement. DWM takes a frame or two to start drawing
/// a new registration; dropping the old one at once showed the preview
/// blank for those frames, which is what a window brought to the front
/// during the close used to do.
const RESTACK_OVERLAP: Duration = Duration::from_millis(100);

/// Points `dest`'s live previews at exactly `items`, registering what is
/// new, moving what already existed, and dropping what is gone.
///
/// `items` is bottom first: each is the source, where it goes, and which
/// part of the source to show (`None` for all of it). The order matters
/// on the desktop end of the transition, where previews overlap exactly
/// as their windows do and have to be stacked the same way.
///
/// Called every frame the overview paints, so it is written to do nothing
/// but a cheap property update in the common case — registration only
/// happens the first time a given source appears, or when the stacking
/// asked for no longer matches. Then only the previews from the first
/// misplaced one upward are registered again, and each old registration
/// keeps drawing underneath its new one for [`RESTACK_OVERLAP`].
/// Returns the source handles whose placements succeeded this frame.
pub(crate) fn sync(dest: HWND, items: &[(HWND, RECT, Option<RECT>)]) -> Vec<isize> {
    sync_layer(dest, items, false)
}

// A source can be visible in both the picker and its workspace miniature.
// Search hides only the picker. Each layer owns independent registrations.
pub(super) fn sync_strip(dest: HWND, items: &[(HWND, RECT, Option<RECT>)]) {
    sync_layer(dest, items, true);
}

fn sync_layer(dest: HWND, items: &[(HWND, RECT, Option<RECT>)], strip: bool) -> Vec<isize> {
    let mut client = RECT::default();
    // SAFETY: a failed query leaves an empty viewport, retiring old previews.
    unsafe { let _ = GetClientRect(dest, &mut client); }
    let items: Vec<_> = items.iter().filter_map(|&(source, rect, part)| {
        let (rect, part) = placement(rect, part, client)?;
        can_preview(source).then_some((source, rect, part))
    }).collect();
    let now = Instant::now();
    REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        let slot = registry.entry((dest.0 as isize, strip)).or_default();
        let wanted: Vec<isize> = items.iter().map(|(h, _, _)| h.0 as isize).collect();

        // Anything no longer in `items` (window closed, moved workspace,
        // scrolled out) loses its registration, or DWM would keep
        // compositing it at its last rect.
        let registered: Vec<isize> = slot.live.iter().map(|(source, _)| *source).collect();
        let keep = kept_prefix(&registered, &wanted);
        let mut kept = 0;
        let mut live = Vec::with_capacity(slot.live.len());
        for (source, handle) in slot.live.drain(..) {
            if !wanted.contains(&source) {
                // SAFETY: the handle was registered by this module and
                // leaves the registry in the same step.
                unsafe {
                    let _ = DwmUnregisterThumbnail(handle);
                }
            } else if kept < keep {
                kept += 1;
                live.push((source, handle));
            } else {
                slot.retiring.push((source, handle, now + RESTACK_OVERLAP));
            }
        }
        slot.live = live;
        slot.retiring.retain(|&(source, handle, until)| {
            let keep = now < until && wanted.contains(&source);
            if !keep {
                // SAFETY: as above.
                unsafe {
                    let _ = DwmUnregisterThumbnail(handle);
                }
            }
            keep
        });

        for (source, rect, part) in &items {
            let key = source.0 as isize;
            let handle = match slot.live.iter().find(|(s, _)| *s == key) {
                Some(&(_, existing)) => existing,
                None => {
                    // SAFETY: both are live top-level windows; the
                    // returned handle is kept in the registry until
                    // `clear` or the sweep above unregisters it.
                    let Ok(handle) = (unsafe { DwmRegisterThumbnail(dest, *source) }) else {
                        slot.drop_retiring(key);
                        continue;
                    };
                    slot.live.push((key, handle));
                    handle
                }
            };
            let mut props = thumbnail_props(*rect, *part);
            props.fVisible = (!slot.hidden).into();
            // On failure DWM may keep showing the previous destination.
            // Retire that handle now so the next frame can register afresh.
            if !update_or_release(handle, &props) {
                slot.live.retain(|&(s, _)| s != key);
                slot.drop_retiring(key);
                continue;
            }
            slot.retiring.retain(|&(s, old, _)| s != key || update_or_release(old, &props));
        }
        slot.live.iter().map(|&(s, _)| s).collect()
    })
}

fn update_or_release(handle: isize, props: &DWM_THUMBNAIL_PROPERTIES) -> bool {
    // SAFETY: registry-owned handle, removed by the caller on failure.
    unsafe {
        if DwmUpdateThumbnailProperties(handle, props).is_ok() { return true; }
        let _ = DwmUnregisterThumbnail(handle);
        false
    }
}

impl Registrations {
    fn drop_retiring(&mut self, source: isize) {
        self.retiring.retain(|&(s, handle, _)| {
            if s != source { return true; }
            // SAFETY: the replaced registration leaves the registry here.
            unsafe { let _ = DwmUnregisterThumbnail(handle); }
            false
        });
    }
}

pub(super) fn thumbnail_props(rect: RECT, part: Option<RECT>) -> DWM_THUMBNAIL_PROPERTIES {
    let mut props = DWM_THUMBNAIL_PROPERTIES {
        dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY | DWM_TNP_OPACITY,
        rcDestination: rect,
        fVisible: true.into(),
        // The whole window, title bar included. A preview starts out
        // exactly covering its window, and only the client area
        // stretched over that rect is a visibly different picture.
        fSourceClientAreaOnly: false.into(),
        opacity: 255,
        ..Default::default()
    };
    if let Some(part) = part {
        props.dwFlags |= DWM_TNP_RECTSOURCE;
        props.rcSource = part;
    }
    props
}

/// DWM composes previews above the entire destination, including search.
/// Update idle previews immediately and remember the setting for future frames.
pub(crate) fn set_hidden(dest: HWND, hidden: bool) {
    REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        let slot = registry.entry((dest.0 as isize, false)).or_default();
        if slot.hidden == hidden {
            return;
        }
        slot.hidden = hidden;
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_VISIBLE,
            fVisible: (!hidden).into(),
            ..Default::default()
        };
        slot.live.retain(|&(_, handle)| update_or_release(handle, &props));
        slot.retiring.retain(|&(_, handle, _)| update_or_release(handle, &props));
    });
}

/// Drops every live preview for `dest`. Called when the overview closes,
/// and when its window is destroyed — leaving registrations alive would
/// keep DWM compositing previews over a window that is no longer showing
/// them.
pub(crate) fn clear(dest: HWND) {
    for strip in [false, true] {
        clear_layer(dest, strip);
    }
}

fn clear_layer(dest: HWND, strip: bool) {
    REGISTRY.with(|registry| {
        let Some(slot) = registry.borrow_mut().remove(&(dest.0 as isize, strip)) else {
            return;
        };
        let retiring = slot.retiring.into_iter().map(|(_, handle, _)| handle);
        for handle in slot.live.into_iter().map(|(_, handle)| handle).chain(retiring) {
            // SAFETY: as in `sync`'s stale path.
            unsafe {
                let _ = DwmUnregisterThumbnail(handle);
            }
        }
    });
}

/// Whether a still capture is worth taking for `source` when the
/// overview is built.
///
/// A window DWM will preview live needs no still: the live thumbnail is
/// laid over the same rect from the first frame, so the capture is never
/// seen. Taking one anyway cost ~31ms *per window* on the open path, all
/// of it blocking the animation's first frame — which is what made
/// Activities freeze before it appeared.
///
/// Everything else does need one: a window parked on another workspace
/// is hidden and has no live contents, and that still is the only thing
/// that can represent it.
///
/// A minimized window is the exception: it renders nothing, so capturing
/// it gives a blank picture (measured, even at the instant Windows
/// announces the minimize). Its picture is the one `last_seen` kept from
/// before it was minimized, or none.
pub(crate) fn needs_still_capture(previewable: bool, has_capture: bool, iconic: bool) -> bool {
    !has_capture && !previewable && !iconic
}

#[cfg(test)]
mod stacking_tests {
    use super::*;

    #[test]
    fn the_same_order_keeps_everything() {
        assert_eq!(kept_prefix(&[1, 2, 3], &[1, 2, 3]), 3);
        assert_eq!(kept_prefix(&[], &[1, 2]), 0);
    }

    #[test]
    fn a_dropped_source_or_one_added_on_top_moves_nothing() {
        assert_eq!(kept_prefix(&[1, 2, 3], &[1, 3]), 2);
        assert_eq!(kept_prefix(&[1, 3], &[1, 3, 4]), 2);
    }

    #[test]
    fn a_source_raised_to_the_top_reregisters_only_from_where_it_was() {
        assert_eq!(kept_prefix(&[1, 2, 3, 4], &[1, 3, 4, 2]), 1);
        assert_eq!(kept_prefix(&[1, 2], &[2, 1, 5]), 0);
    }

    #[test]
    fn a_new_source_underneath_an_existing_one_lifts_what_is_above_it() {
        assert_eq!(kept_prefix(&[1, 2], &[1, 9, 2]), 1);
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn an_on_screen_window_needs_no_still_because_it_gets_a_live_one() {
        assert!(!needs_still_capture(true, false, false));
    }

    #[test]
    fn a_hidden_window_still_needs_one() {
        assert!(needs_still_capture(false, false, false));
    }

    /// Measured: capturing a minimized window, even at the instant
    /// Windows announces the minimize, gives a blank picture. Its picture
    /// comes from before (`last_seen`) or not at all.
    #[test]
    fn a_minimized_window_is_never_captured() {
        assert!(!needs_still_capture(false, false, true));
    }

    #[test]
    fn nothing_is_recaptured_when_a_capture_already_exists() {
        assert!(!needs_still_capture(false, true, false));
        assert!(!needs_still_capture(true, true, false));
    }
}
