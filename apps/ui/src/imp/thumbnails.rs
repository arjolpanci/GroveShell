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
//! - **A hidden source renders nothing.** Windows parked on another
//!   workspace are hidden with `ShowWindow`, so they have no live contents
//!   to show and keep their park-time capture. Only windows that are
//!   actually on screen get a live preview, which is exactly the set the
//!   user is looking at when Activities opens.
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
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};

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

/// Whether `source` can show a live preview right now.
///
/// A hidden window (parked on another workspace, or minimized) has no
/// live contents for DWM to composite, so the caller keeps its captured
/// snapshot instead of showing an empty slot.
pub(crate) fn can_preview(source: HWND) -> bool {
    // SAFETY: plain queries; a stale handle reports false rather than
    // misbehaving.
    unsafe { previewable(IsWindowVisible(source).as_bool(), IsIconic(source).as_bool()) }
}

/// Whether DWM has anything live to composite for a source window.
///
/// Minimized is the case that bit: a minimized window still reports
/// `IsWindowVisible == true`, so checking visibility alone registered a
/// thumbnail for it. DWM then composited a blank grey rectangle — above
/// this window's own content, so it covered the snapshot and the title
/// chip that would otherwise have shown, and nothing could paint over
/// it.
pub(crate) fn previewable(visible: bool, iconic: bool) -> bool {
    visible && !iconic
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
        // Parked on another workspace: `ShowWindow(SW_HIDE)`.
        assert!(!previewable(false, false));
        assert!(!previewable(false, true));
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
pub(crate) fn sync(dest: HWND, items: &[(HWND, RECT, Option<RECT>)]) {
    sync_layer(dest, items, false);
}

// A source can be visible in both the picker and its workspace miniature.
// Search hides only the picker. Each layer owns independent registrations.
pub(super) fn sync_strip(dest: HWND, items: &[(HWND, RECT, Option<RECT>)]) {
    sync_layer(dest, items, true);
}

fn sync_layer(dest: HWND, items: &[(HWND, RECT, Option<RECT>)], strip: bool) {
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

        for (source, rect, part) in items {
            let key = source.0 as isize;
            let handle = match slot.live.iter().find(|(s, _)| *s == key) {
                Some(&(_, existing)) => existing,
                None => {
                    // SAFETY: both are live top-level windows; the
                    // returned handle is kept in the registry until
                    // `clear` or the sweep above unregisters it.
                    let Ok(handle) = (unsafe { DwmRegisterThumbnail(dest, *source) }) else {
                        continue;
                    };
                    slot.live.push((key, handle));
                    handle
                }
            };
            let mut props = thumbnail_props(*rect, *part);
            props.fVisible = (!slot.hidden).into();
            // SAFETY: `handle` came from a successful registration above
            // and has not been unregistered; `props` is a local that
            // outlives the call.
            unsafe {
                let _ = DwmUpdateThumbnailProperties(handle, &props);
            }
            // The outgoing registration follows the same rect, so it is
            // hidden exactly under its replacement.
            for &(_, old, _) in slot.retiring.iter().filter(|(s, _, _)| *s == key) {
                // SAFETY: as above; retiring handles are still registered.
                unsafe {
                    let _ = DwmUpdateThumbnailProperties(old, &props);
                }
            }
        }
    });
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
        let retiring = slot.retiring.iter().map(|&(_, handle, _)| handle);
        for handle in slot.live.iter().map(|&(_, handle)| handle).chain(retiring) {
            // SAFETY: both sets of handles stay registered throughout the call.
            unsafe {
                let _ = DwmUpdateThumbnailProperties(handle, &props);
            }
        }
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
