//! One background pass for shell panels. Foreground content stays opaque.
use super::{
    canvas::{Canvas, D2DCanvas},
    design::{color, material::Surface},
};
use groveshell_config::{AppearanceConfig, Glass, GlassTheme};
use std::cell::Cell;
use windows::Win32::{
    Foundation::{COLORREF, RECT},
    Graphics::Direct2D::{Common::D2D_RECT_F, ID2D1DeviceContext},
};

#[derive(Clone, Copy, Default)]
struct Theme {
    glass: GlassTheme,
    bar_blur: bool,
    high_contrast: bool,
}

// Paint can run while AppState is borrowed, including during window creation.
thread_local! { static THEME: Cell<Theme> = Cell::new(Theme::default()); }

pub(super) fn configure(a: &AppearanceConfig) {
    THEME.set(Theme {
        glass: a.glass,
        bar_blur: a.top_bar_blur,
        high_contrast: a.high_contrast,
    });
}

pub(super) fn blur(surface: Surface) -> bool {
    let t = THEME.get();
    !t.high_contrast
        && match surface {
            Surface::Bar => t.bar_blur,
            Surface::Flyout => !t.glass.disable_flyout_blur,
            Surface::Window => true,
        }
}

#[derive(Clone, Copy)]
pub(super) enum Panel {
    Bar,
    ControlCenter,
    Calendar,
    Dock,
}

impl Theme {
    fn layers(self, panel: Panel) -> (f32, f32) {
        if self.high_contrast {
            return (1.0, 0.0);
        }
        let g = self.glass;
        let Glass {
            transparency,
            gloss,
        } = match panel {
            Panel::Bar => g.bar,
            Panel::ControlCenter => g.control_center,
            Panel::Calendar => g.calendar,
            Panel::Dock => g.dock,
        }
        .unwrap_or(g.shared);
        (
            1.0 - transparency.min(100) as f32 / 100.0,
            gloss.min(100) as f32 / 100.0,
        )
    }
}

pub(super) fn paint(c: &mut dyn Canvas, rect: RECT, radius: i32, panel: Panel) {
    let (opacity, gloss) = THEME.get().layers(panel);
    c.fill_round_rect_alpha(rect, radius, COLORREF(color::surface_raised()), opacity);
    if gloss == 0.0 || !c.supports_alpha() {
        return;
    }
    c.fill_round_rect_alpha(rect, radius, COLORREF(color::accent()), gloss * 0.18);
    c.glass_reflection(rect, radius, gloss);
}

pub(super) fn paint_dock(ctx: &ID2D1DeviceContext, dpi: u32, r: D2D_RECT_F, radius: f32) {
    let rect = RECT {
        left: r.left.round() as i32,
        top: r.top.round() as i32,
        right: r.right.round() as i32,
        bottom: r.bottom.round() as i32,
    };
    paint(
        &mut D2DCanvas::new(ctx, dpi),
        rect,
        radius.round() as i32,
        Panel::Dock,
    );
    super::gpu::stroke_rounded_rect(ctx, r, radius, color::stroke(), 0.6, 1.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overrides_are_local_and_high_contrast_wins() {
        let mut t = Theme::default();
        t.glass.shared = Glass {
            transparency: 50,
            gloss: 25,
        };
        t.glass.bar = Some(Glass {
            transparency: 200,
            gloss: 120,
        });
        assert_eq!(t.layers(Panel::Bar), (0.0, 1.0));
        for panel in [Panel::Dock, Panel::Calendar, Panel::ControlCenter] {
            assert_eq!(t.layers(panel), (0.5, 0.25));
        }
        t.high_contrast = true;
        assert_eq!(t.layers(Panel::Bar), (1.0, 0.0));
    }
}
