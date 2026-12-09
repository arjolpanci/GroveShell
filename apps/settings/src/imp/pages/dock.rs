//! Dock settings: where and when the dock appears, and the behaviours
//! it offers. Rows that only make sense with a dock on the desktop live
//! in their own card, shown only in the `always` and `autohide` modes.

use groveshell_config::Config;
use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Row};

use super::{option_index, Page};
use crate::imp::config_store;

const ROW_ALIGNMENT: u32 = 1;
const ROW_ICON_SIZE: u32 = 2;
const ROW_MODE: u32 = 3;
const ROW_PICKER: u32 = 4;
const ROW_PICKER_HOVER: u32 = 5;
const ROW_EXPLORER_STACK: u32 = 6;
const ROW_SCROLL: u32 = 7;
const ROW_MIDDLE_CLICK: u32 = 8;
const ROW_HOTKEYS: u32 = 9;
const ROW_MAGNIFY: u32 = 10;
const ROW_MAGNIFY_AMOUNT: u32 = 11;
const ROW_FILE_DROP: u32 = 12;
const ROW_CLICK_MINIMIZES: u32 = 13;
const ROW_MINIMIZE_EFFECT: u32 = 14;
const ROW_LAUNCH_BOUNCE: u32 = 15;
const ROW_ATTENTION_BOUNCE: u32 = 16;
const ROW_INTELLIHIDE: u32 = 17;
const ROW_DOWNLOADS: u32 = 18;
const ROW_RECYCLE_BIN: u32 = 19;

const ALIGNMENT_OPTIONS: [&str; 3] = ["left", "center", "right"];
const MODE_OPTIONS: [&str; 3] = ["overview", "always", "autohide"];
const EFFECT_OPTIONS: [&str; 3] = ["genie", "scale", "off"];

pub(crate) struct DockPage;

impl DockPage {
    pub(crate) fn new() -> Self {
        Self
    }
}

fn toggle(id: u32, title: &str, description: &str, glyph: &'static str, on: bool) -> Row {
    let row = Row::new(id, title).with_glyph(glyph).with_control(Control::Toggle { on });
    if description.is_empty() {
        row
    } else {
        row.with_description(description)
    }
}

/// The page for `config`: the placement card, the card for both docks,
/// and the desktop-dock card when a dock is on the desktop.
fn cards_for(config: &Config) -> Vec<Card> {
    let dock = &config.dock;
    let mode = config.appearance.dock_mode.as_str();
    let mut cards = vec![Card::new(vec![
        Row::new(ROW_MODE, "Show the dock")
            .with_description("On the desktop, only in Activities, or hidden until you reach for it")
            .with_glyph(glyph::DOCK)
            .with_control(Control::Choice {
                options: &MODE_OPTIONS,
                selected: option_index(&MODE_OPTIONS, mode, 0),
            }),
        Row::new(ROW_ALIGNMENT, "Alignment")
            .with_description("Where the dock sits along the screen edge")
            .with_glyph(glyph::DOCK)
            .with_control(Control::Choice {
                options: &ALIGNMENT_OPTIONS,
                selected: option_index(&ALIGNMENT_OPTIONS, &config.appearance.dock_alignment, 1),
            }),
        Row::new(ROW_ICON_SIZE, "Icon size")
            .with_description("How large the dock's icons are")
            .with_glyph(glyph::RESIZE)
            .with_control(Control::Slider {
                value: config.appearance.dock_icon_size as f32,
                min: 32.0,
                max: 64.0,
                unit: "px",
            }),
    ])];

    let mut apps = vec![
        toggle(
            ROW_PICKER,
            "Window picker",
            "Choose from previews when an app has several windows",
            glyph::OVERVIEW,
            dock.window_picker,
        ),
        toggle(
            ROW_PICKER_HOVER,
            "Open picker on hover",
            "Show the previews when you rest the pointer on the icon",
            glyph::OVERVIEW,
            dock.picker_on_hover,
        ),
        toggle(
            ROW_EXPLORER_STACK,
            "Explorer stack",
            "Click File Explorer to fan out your Quick Access folders; double-click to open it",
            glyph::FOLDER,
            dock.explorer_stack,
        ),
        toggle(
            ROW_SCROLL,
            "Scroll to switch windows",
            "Scroll over an icon to cycle that app's windows",
            glyph::WORKSPACES,
            dock.scroll_cycles_windows,
        ),
        toggle(ROW_MIDDLE_CLICK, "Middle-click opens a new window", "", glyph::INPUT, dock.middle_click_new_window),
        toggle(
            ROW_HOTKEYS,
            "Super + number",
            "Super+1 to Super+9 open or switch to dock apps",
            glyph::INPUT,
            dock.number_hotkeys,
        ),
        toggle(
            ROW_MAGNIFY,
            "Magnification",
            "Icons grow as the pointer passes over them",
            glyph::SEARCH,
            dock.magnification,
        ),
    ];
    if dock.magnification {
        apps.push(
            Row::new(ROW_MAGNIFY_AMOUNT, "Magnification amount")
                .with_description("How large the icon under the pointer grows")
                .with_glyph(glyph::RESIZE)
                .with_control(Control::Slider { value: dock.magnification_amount, min: 1.0, max: 2.0, unit: "×" }),
        );
    }
    apps.push(toggle(
        ROW_FILE_DROP,
        "Drop files on icons",
        "Open files by dropping them on an app",
        glyph::DOCUMENT,
        dock.file_drop,
    ));
    cards.push(Card::with_caption("Windows & apps", apps));

    if matches!(mode, "always" | "autohide") {
        let mut desktop = vec![
            toggle(
                ROW_CLICK_MINIMIZES,
                "Click to minimize",
                "Clicking the app in front minimizes it",
                glyph::DOCK,
                dock.click_minimizes_focused,
            ),
            Row::new(ROW_MINIMIZE_EFFECT, "Minimize effect")
                .with_description("How windows go into the dock")
                .with_glyph(glyph::BACKDROP)
                .with_control(Control::Choice {
                    options: &EFFECT_OPTIONS,
                    selected: option_index(&EFFECT_OPTIONS, &dock.minimize_effect, 0),
                }),
            toggle(
                ROW_LAUNCH_BOUNCE,
                "Launch bounce",
                "Icons bounce while their app starts",
                glyph::STARTUP,
                dock.launch_bounce,
            ),
            toggle(
                ROW_ATTENTION_BOUNCE,
                "Attention bounce",
                "Bounce when an app asks for attention",
                glyph::WARNING,
                dock.attention_bounce,
            ),
        ];
        if mode == "autohide" {
            desktop.push(toggle(
                ROW_INTELLIHIDE,
                "Intellihide",
                "Only hide when a window covers the dock",
                glyph::DOCK,
                dock.intellihide,
            ));
        }
        desktop.push(toggle(
            ROW_DOWNLOADS,
            "Downloads stack",
            "Your newest downloads, a click away",
            glyph::DOWNLOAD,
            dock.show_downloads,
        ));
        desktop.push(toggle(
            ROW_RECYCLE_BIN,
            "Recycle Bin",
            "Open or empty it, or drop files on it",
            glyph::REPAIR,
            dock.show_recycle_bin,
        ));
        cards.push(Card::with_caption("Desktop dock", desktop));
    }
    cards
}

impl Page for DockPage {
    fn cards(&self) -> Vec<Card> {
        cards_for(&config_store::current())
    }

    fn on_activate(&mut self, id: u32) {
        let flip: fn(&mut Config) = match id {
            ROW_PICKER => |c| c.dock.window_picker = !c.dock.window_picker,
            ROW_PICKER_HOVER => |c| c.dock.picker_on_hover = !c.dock.picker_on_hover,
            ROW_EXPLORER_STACK => |c| c.dock.explorer_stack = !c.dock.explorer_stack,
            ROW_SCROLL => |c| c.dock.scroll_cycles_windows = !c.dock.scroll_cycles_windows,
            ROW_MIDDLE_CLICK => |c| c.dock.middle_click_new_window = !c.dock.middle_click_new_window,
            ROW_HOTKEYS => |c| c.dock.number_hotkeys = !c.dock.number_hotkeys,
            ROW_MAGNIFY => |c| c.dock.magnification = !c.dock.magnification,
            ROW_FILE_DROP => |c| c.dock.file_drop = !c.dock.file_drop,
            ROW_CLICK_MINIMIZES => |c| c.dock.click_minimizes_focused = !c.dock.click_minimizes_focused,
            ROW_LAUNCH_BOUNCE => |c| c.dock.launch_bounce = !c.dock.launch_bounce,
            ROW_ATTENTION_BOUNCE => |c| c.dock.attention_bounce = !c.dock.attention_bounce,
            ROW_INTELLIHIDE => |c| c.dock.intellihide = !c.dock.intellihide,
            ROW_DOWNLOADS => |c| c.dock.show_downloads = !c.dock.show_downloads,
            ROW_RECYCLE_BIN => |c| c.dock.show_recycle_bin = !c.dock.show_recycle_bin,
            _ => return,
        };
        config_store::update(flip);
    }

    fn on_value(&mut self, id: u32, value: f32) {
        match id {
            ROW_ICON_SIZE => {
                config_store::update(|c| c.appearance.dock_icon_size = value.round() as u32);
            }
            ROW_ALIGNMENT => {
                let choice = ALIGNMENT_OPTIONS
                    .get(value as usize)
                    .copied()
                    .unwrap_or("center")
                    .to_string();
                config_store::update(|c| c.appearance.dock_alignment = choice.clone());
            }
            ROW_MODE => {
                let choice = MODE_OPTIONS.get(value as usize).copied().unwrap_or("overview").to_string();
                config_store::update(|c| c.appearance.dock_mode = choice.clone());
            }
            ROW_MAGNIFY_AMOUNT => {
                // Steps of 0.05 so the label never shows a jittery value.
                let amount = ((value * 20.0).round() / 20.0).clamp(1.0, 2.0);
                config_store::update(|c| c.dock.magnification_amount = amount);
            }
            ROW_MINIMIZE_EFFECT => {
                let choice = EFFECT_OPTIONS.get(value as usize).copied().unwrap_or("genie").to_string();
                config_store::update(|c| c.dock.minimize_effect = choice.clone());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_mode(mode: &str) -> Config {
        let mut config = Config::default();
        config.appearance.dock_mode = mode.to_string();
        config
    }

    fn has_row(cards: &[Card], id: u32) -> bool {
        cards.iter().flat_map(|c| c.rows.iter()).any(|r| r.id == id)
    }

    #[test]
    fn desktop_card_only_in_desktop_modes() {
        assert_eq!(cards_for(&with_mode("overview")).len(), 2);
        assert_eq!(cards_for(&with_mode("always")).len(), 3);
        assert_eq!(cards_for(&with_mode("autohide")).len(), 3);
    }

    #[test]
    fn intellihide_row_only_in_autohide() {
        assert!(!has_row(&cards_for(&with_mode("always")), ROW_INTELLIHIDE));
        assert!(has_row(&cards_for(&with_mode("autohide")), ROW_INTELLIHIDE));
    }

    #[test]
    fn magnification_amount_hidden_while_magnification_is_off() {
        let mut config = with_mode("overview");
        assert!(has_row(&cards_for(&config), ROW_MAGNIFY_AMOUNT));
        config.dock.magnification = false;
        assert!(!has_row(&cards_for(&config), ROW_MAGNIFY_AMOUNT));
    }
}
