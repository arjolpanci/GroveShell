//! Hover feedback, the same in every GroveShell panel: what the pointer is
//! over lights up with a soft tint, raised controls stand on a drop
//! shadow that deepens as the pointer arrives, and both ease in and out
//! rather than snapping.
//!
//! Each panel keeps a list of glow levels, one per recently hovered
//! target, and steps it every frame with [`step_glows`]; painting reads a
//! target's level back through [`ease`] and hands it to [`wash`] and
//! [`raised`]. Keyboard focus is not hover: it keeps its own ring.

use windows::Win32::Foundation::{COLORREF, RECT};

use crate::canvas::Canvas;
use crate::runtime::{high_contrast, light_theme, scaled};

/// How long a glow takes to come up or go down.
pub const HOVER_MS: u32 = 120;

/// How far one frame moves a glow, at the current animation settings.
/// Reduced motion (or a zero scale) makes it jump.
pub fn frame_step() -> f32 {
    let duration = crate::design::motion::effective_ms(HOVER_MS);
    if duration == 0 {
        1.0
    } else {
        crate::design::motion::FRAME_INTERVAL_MS as f32 / duration as f32
    }
}

/// Moves every glow one frame toward lit (`hover`) or out (everything
/// else), dropping the ones that have gone out. Whether anything moved,
/// which is whether the panel needs another frame.
pub fn step_glows<K: PartialEq + Copy>(glows: &mut Vec<(K, f32)>, hover: Option<K>, step: f32) -> bool {
    if let Some(h) = hover {
        if !glows.iter().any(|(k, _)| *k == h) {
            glows.push((h, 0.0));
        }
    }
    let mut moved = false;
    for (key, level) in glows.iter_mut() {
        let next = if Some(*key) == hover { (*level + step).min(1.0) } else { (*level - step).max(0.0) };
        moved |= next != *level;
        *level = next;
    }
    glows.retain(|(k, level)| *level > 0.0 || Some(*k) == hover);
    moved
}

/// A target's glow, eased for painting: 0 at rest, 1 fully lit.
pub fn ease<K: PartialEq>(glows: &[(K, f32)], key: K) -> f32 {
    let level = glows.iter().find(|(k, _)| *k == key).map_or(0.0, |(_, v)| *v);
    crate::design::motion::ease_out_cubic(level)
}

/// The tint hovering lays over whatever it lights up, and its strength
/// when fully lit: a little white on the dark theme, a little black on
/// the light one, so it reads on any fill, accent included.
pub fn tint() -> (COLORREF, f32) {
    if light_theme() {
        (COLORREF(0x0000_0000), 0.06)
    } else {
        (COLORREF(0x00FF_FFFF), 0.10)
    }
}

/// `color` lightened `amount` of the way toward white, for the GDI
/// backend, which cannot tint.
fn lighter(color: u32, amount: f32) -> COLORREF {
    let mix = |c: u32| (c as f32 + (255.0 - c as f32) * amount).round() as u32;
    COLORREF(mix(color & 0xFF) | (mix((color >> 8) & 0xFF) << 8) | (mix((color >> 16) & 0xFF) << 16))
}

/// Lights `rect` up by `level` (0..1) of the hover tint. On GDI a
/// lightened `base` stands in once the glow is mostly up. High contrast
/// skips it: its palette has no tints, and panels ring the hovered
/// target there instead.
pub fn wash(c: &mut dyn Canvas, rect: RECT, radius: i32, base: u32, level: f32) {
    if level <= 0.0 || high_contrast() {
        return;
    }
    if c.supports_alpha() {
        let (color, strength) = tint();
        c.fill_round_rect_alpha(rect, radius, color, strength * level);
    } else if level >= 0.5 {
        c.fill_round_rect(rect, radius, lighter(base, 0.12));
    }
}

/// A control standing on its surface: its fill over a soft drop shadow,
/// which deepens and spreads as `lift` (the hover glow, 0..1) rises.
///
/// The shadow is a few concentric translucent rings, so it fades out
/// rather than ending in an edge. Skipped on GDI, where each ring would
/// be an opaque black band, and in high contrast.
pub fn raised(c: &mut dyn Canvas, dpi: u32, rect: RECT, radius: i32, color: u32, lift: f32) {
    if c.supports_alpha() && !high_contrast() {
        const RINGS: i32 = 4;
        let px = scaled(1, dpi) as f32;
        let drop = (px * (1.0 + 2.0 * lift)).round() as i32;
        let alpha = 0.035 + 0.04 * lift;
        for k in (1..=RINGS).rev() {
            let grow = (k as f32 * px * (1.0 + 0.6 * lift)).round() as i32;
            let ring = RECT {
                left: rect.left - grow,
                top: rect.top - grow + drop,
                right: rect.right + grow,
                bottom: rect.bottom + grow + drop,
            };
            c.fill_round_rect_alpha(ring, radius + grow, COLORREF(0), alpha);
        }
    }
    c.fill_round_rect(rect, radius, COLORREF(color));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glow_rises_under_the_pointer_and_fades_after_it_leaves() {
        let mut glows = Vec::new();
        assert!(step_glows(&mut glows, Some(1u32), 0.5));
        assert_eq!(glows, vec![(1, 0.5)]);
        step_glows(&mut glows, Some(1), 0.5);
        assert!(!step_glows(&mut glows, Some(1), 0.5), "fully lit stays put");
        step_glows(&mut glows, Some(2), 0.5);
        assert_eq!(glows, vec![(1, 0.5), (2, 0.5)], "the old fades while the new rises");
        step_glows(&mut glows, None, 0.5);
        step_glows(&mut glows, None, 0.5);
        assert!(glows.is_empty(), "gone-out glows are dropped: {glows:?}");
    }

    #[test]
    fn eased_glow_runs_from_rest_to_lit() {
        let glows = vec![(7u32, 1.0), (8, 0.5)];
        assert_eq!(ease(&glows, 7), 1.0);
        assert_eq!(ease(&glows, 9), 0.0, "an unknown target is at rest");
        let half = ease(&glows, 8);
        assert!(half > 0.5 && half < 1.0, "ease-out runs ahead of linear: {half}");
    }

    #[test]
    fn lightening_moves_toward_white() {
        assert_eq!(lighter(0x0000_0000, 1.0).0, 0x00FF_FFFF);
        assert_eq!(lighter(0x0020_2020, 0.0).0, 0x0020_2020);
    }
}
