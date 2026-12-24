//! Shared shell material and per-panel overrides.
use groveshell_config::{AppearanceConfig, Glass, GlassTheme};
use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Row};

use super::Page;
use crate::imp::config_store;

const HEIGHT: u32 = 1;
const BAR_BLUR: u32 = 2;
const FLYOUT_BLUR: u32 = 3;
const ALL_MONITORS: u32 = 4;
const RESET: u32 = 5;
const AUTO_SCALE: u32 = 6;
const SCALE: u32 = 7;
const CLOCK_DATE: u32 = 8;
// Each group reserves its base for the override switch and +1/+2 for sliders.
const SHARED: u32 = 10;
const BAR: u32 = 20;
const CONTROL: u32 = 30;
const CALENDAR: u32 = 40;
const DOCK: u32 = 50;

pub(crate) struct TopBarPage;

impl TopBarPage {
    pub(crate) fn new() -> Self {
        Self
    }
}

fn toggle(id: u32, title: &str, on: bool) -> Row {
    Row::new(id, title)
        .with_glyph(glyph::BACKDROP)
        .with_control(Control::Toggle { on })
}

fn sliders(base: u32, glass: Glass) -> [Row; 2] {
    [
        (1, "Transparency", glass.transparency),
        (2, "Gloss", glass.gloss),
    ]
    .map(|(offset, title, value)| {
        Row::new(base + offset, title)
            .with_glyph(glyph::BACKDROP)
            .with_control(Control::Slider {
                value: value.min(100) as f32,
                min: 0.0,
                max: 100.0,
                unit: "%",
            })
    })
}

fn cards_for(a: &AppearanceConfig) -> Vec<Card> {
    let g = a.glass;
    let mut shared = vec![
        Row::new(RESET, "Default glass")
            .with_description("Restore shared settings and clear panel overrides")
            .with_control(Control::Action { label: "Reset" }),
    ];
    shared.extend(sliders(SHARED, g.shared));
    shared.push(toggle(
        FLYOUT_BLUR,
        "Blur Control Center and calendar",
        !g.disable_flyout_blur,
    ));
    let auto = a.overview_scale_percent.is_none();
    let mut scaling = vec![
        Row::new(AUTO_SCALE, "Auto")
            .with_glyph(glyph::RESIZE)
            .with_description("Use each monitor's Windows scale for the dock, Activities and search.")
            .with_control(Control::Toggle { on: auto }),
    ];
    if !auto {
        scaling.push(
            Row::new(SCALE, "Scale relative to Windows")
                .with_glyph(glyph::RESIZE)
                .with_control(Control::Slider {
                    value: a.overview_scale() as f32,
                    min: AppearanceConfig::MIN_SCALE as f32,
                    max: AppearanceConfig::MAX_SCALE as f32,
                    unit: "%",
                }),
        );
    }
    let mut cards = vec![
        Card::with_caption("Scaling", scaling),
        Card::with_caption("Shared appearance", shared),
    ];
    for (id, name, custom) in [
        (BAR, "Top bar", g.bar),
        (CONTROL, "Control Center", g.control_center),
        (CALENDAR, "Calendar", g.calendar),
        (DOCK, "Dock", g.dock),
    ] {
        let mut rows = Vec::new();
        if id == BAR {
            rows.push(
                toggle(
                    ALL_MONITORS,
                    "Clock and Control Center on all monitors",
                    a.clock_and_controls_on_all_monitors,
                )
                .with_description("Turn off to show both only on your main monitor."),
            );
            rows.push(
                toggle(CLOCK_DATE, "Show date beside clock", a.show_clock_date)
                    .with_description("Use the short date format from Windows regional settings."),
            );
            rows.push(
                Row::new(HEIGHT, "Height")
                    .with_glyph(glyph::RESIZE)
                    .with_control(Control::Slider {
                        value: a.top_bar_height as f32,
                        min: 24.0,
                        max: 48.0,
                        unit: "px",
                    }),
            );
            rows.push(
                toggle(BAR_BLUR, "Blur behind the bar", a.top_bar_blur).with_description(
                    "Use Acrylic behind the tint. Raise transparency to see more blur.",
                ),
            );
        }
        rows.push(toggle(
            id,
            "Customize transparency and gloss",
            custom.is_some(),
        ));
        if let Some(style) = custom {
            rows.extend(sliders(id, style));
        }
        cards.push(Card::with_caption(name, rows));
    }
    cards
}

fn panel(g: &mut GlassTheme, id: u32) -> Option<&mut Option<Glass>> {
    match id {
        BAR => Some(&mut g.bar),
        CONTROL => Some(&mut g.control_center),
        CALENDAR => Some(&mut g.calendar),
        DOCK => Some(&mut g.dock),
        _ => None,
    }
}

fn activate(a: &mut AppearanceConfig, id: u32) {
    let g = &mut a.glass;
    match id {
        AUTO_SCALE => {
            a.overview_scale_percent = a.overview_scale_percent.is_none().then_some(100);
        }
        ALL_MONITORS => {
            a.clock_and_controls_on_all_monitors = !a.clock_and_controls_on_all_monitors;
        }
        CLOCK_DATE => a.show_clock_date = !a.show_clock_date,
        BAR_BLUR => a.top_bar_blur = !a.top_bar_blur,
        FLYOUT_BLUR => g.disable_flyout_blur = !g.disable_flyout_blur,
        RESET => {
            *g = GlassTheme::default();
            a.top_bar_blur = AppearanceConfig::default().top_bar_blur;
        }
        _ => {
            let shared = g.shared;
            if let Some(slot) = panel(g, id) {
                *slot = slot.is_none().then_some(shared);
            }
        }
    }
}

fn set_value(a: &mut AppearanceConfig, id: u32, value: f32) {
    if id == SCALE {
        if let Some(percent) = &mut a.overview_scale_percent {
            *percent = (value.round() as u16)
                .clamp(AppearanceConfig::MIN_SCALE, AppearanceConfig::MAX_SCALE);
        }
        return;
    }
    if id == HEIGHT {
        a.top_bar_height = value.round() as u32;
        return;
    }
    let base = id / 10 * 10;
    let g = &mut a.glass;
    let style = if base == SHARED {
        &mut g.shared
    } else if let Some(Some(style)) = panel(g, base) {
        style
    } else {
        return;
    };
    let percent = value.round().clamp(0.0, 100.0) as u8;
    match id - base {
        1 => style.transparency = percent,
        2 => style.gloss = percent,
        _ => {}
    }
}

impl Page for TopBarPage {
    fn cards(&self) -> Vec<Card> {
        cards_for(&config_store::current().appearance)
    }
    fn on_activate(&mut self, id: u32) {
        config_store::update(|c| activate(&mut c.appearance, id));
    }
    fn on_value(&mut self, id: u32, value: f32) {
        config_store::update(|c| set_value(&mut c.appearance, id, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_date_defaults_on_and_toggles_independently() {
        let mut a = AppearanceConfig::default();
        for expected in [true, false] {
            let cards = cards_for(&a);
            let row = cards.iter().flat_map(|card| &card.rows).find(|r| r.id == CLOCK_DATE).unwrap();
            assert!(matches!(row.control, Control::Toggle { on } if on == expected));
            activate(&mut a, CLOCK_DATE);
            assert!(a.clock_and_controls_on_all_monitors);
        }
    }

    #[test]
    fn scaling_starts_automatic_and_manual_values_stay_in_range() {
        let mut a = AppearanceConfig::default();
        assert_eq!(cards_for(&a)[0].rows.len(), 1);
        assert!(matches!(cards_for(&a)[0].rows[0].control, Control::Toggle { on: true }));
        activate(&mut a, AUTO_SCALE);
        assert_eq!(a.overview_scale_percent, Some(100));
        assert_eq!(cards_for(&a)[0].rows[1].id, SCALE);
        for (value, expected) in [(25.0, 80), (124.8, 125), (500.0, 150)] {
            set_value(&mut a, SCALE, value);
            assert_eq!(a.overview_scale_percent, Some(expected));
        }
        activate(&mut a, AUTO_SCALE);
        set_value(&mut a, SCALE, 110.0);
        assert_eq!(a.overview_scale_percent, None);
    }

    #[test]
    fn shared_sliders_preserve_custom_panels_and_reset_leaves_layout_alone() {
        let mut a = AppearanceConfig::default();
        activate(&mut a, ALL_MONITORS);
        set_value(&mut a, HEIGHT, 40.0);
        activate(&mut a, CONTROL);
        set_value(&mut a, CONTROL + 1, 12.0);
        set_value(&mut a, SHARED + 1, 65.0);
        set_value(&mut a, SHARED + 2, 35.0);
        assert_eq!(a.glass.shared.gloss, 35);
        assert_eq!(a.glass.shared.transparency, 65);
        assert_eq!(a.glass.control_center.unwrap().transparency, 12);
        activate(&mut a, CONTROL);
        assert_eq!(a.glass.control_center, None);
        activate(&mut a, DOCK);
        assert_eq!(a.glass.dock, Some(a.glass.shared));
        activate(&mut a, RESET);
        assert_eq!(a.glass, GlassTheme::default());
        assert_eq!(a.top_bar_height, 40);
        assert!(!a.clock_and_controls_on_all_monitors);
    }
}
