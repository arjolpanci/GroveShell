//! Where everything in the control center goes, and how tall the panel
//! has to be to hold it.
//!
//! One pure function of DPI, page and what is present feeds painting,
//! hit-testing and the window's height alike, so the three can never
//! disagree. Every hit area is a named [`Target`] rather than an index
//! into a list, which is what used to break whenever a row was added.

use windows::Win32::Foundation::RECT;

use super::state::scaled;

/// Panel width at 96 DPI.
pub(crate) const QS_WIDTH: i32 = 420;
/// The tallest the panel can ever be at 96 DPI: the Wi-Fi page with a
/// full network list. The window and its surface are created this tall;
/// the window's visible height follows the current page.
pub(crate) const QS_MAX_HEIGHT: i32 = 480;
/// Network rows shown at once; more scroll.
pub(crate) const MAX_NETWORK_ROWS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Page {
    Home,
    Wifi,
    Bluetooth,
    Theme,
    Airplane,
    Sound,
    Battery,
    /// Sleep, restart, shut down and sign out, opened from the footer's
    /// power button.
    Power,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Toggle {
    Wifi,
    Bluetooth,
    Theme,
    Airplane,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Target {
    Back,
    Toggle(Toggle),
    ToggleMore(Toggle),
    Brightness,
    Mute,
    Volume,
    SoundMore,
    Battery,
    MediaOpen,
    MediaPrev,
    MediaPlayPause,
    MediaNext,
    Settings,
    Lock,
    Power,
    Link(usize),
    Network(usize),
    WifiRefresh,
    WifiAll,
    WifiSaved,
    WifiLogin,
    WifiPassword,
    WifiAutomatic,
    WifiJoin,
    WifiCancel,
}

/// What the current page has to make room for. Anything absent takes no
/// space at all.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Presence {
    pub brightness: bool,
    pub media: bool,
    pub message: bool,
    /// The Wi-Fi page has a status line to show above its list.
    pub summary: bool,
    pub link_count: usize,
    pub network_count: usize,
    pub wifi_password: bool,
    pub wifi_connected: bool,
}

pub(crate) struct PanelLayout {
    pub card: RECT,
    /// The card's bottom edge: the window is exactly this tall.
    pub height: i32,
    /// Every hit area, in reading order, which is also the Tab order.
    pub targets: Vec<(Target, RECT)>,
    /// Where a control-state message ("Applying change…") is drawn.
    pub message: Option<RECT>,
    /// The Wi-Fi page's status line above the network list.
    pub summary: Option<RECT>,
    /// The footer's battery glyph and text.
    pub battery: Option<RECT>,
    /// The hairline above the footer.
    pub divider: Option<RECT>,
    /// The media card's background, when one is shown.
    pub media: Option<RECT>,
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

/// A `size` square whose right edge is `right`, centred on `mid_y`.
fn square_left_of(right: i32, mid_y: i32, size: i32) -> RECT {
    rect(right - size, mid_y - size / 2, right, mid_y - size / 2 + size)
}

pub(crate) fn layout(dpi: u32, page: Page, presence: Presence) -> PanelLayout {
    let s = |v: i32| scaled(v, dpi);
    let pad = s(16);
    let width = s(QS_WIDTH);
    let left = pad;
    let right = width - pad;
    let mut targets = Vec::new();
    let mut out = PanelLayout {
        card: rect(0, 0, width, 0),
        height: 0,
        targets: Vec::new(),
        message: None,
        summary: None,
        battery: None,
        divider: None,
        media: None,
    };

    let mut y;
    if page == Page::Home {
        y = pad;

        // Two columns of pills, each a toggle body plus its arrow.
        let gap = s(8);
        let pill_h = s(52);
        let col_w = (right - left - gap) / 2;
        let more_w = s(38);
        for (row, pair) in [[Toggle::Wifi, Toggle::Bluetooth], [Toggle::Theme, Toggle::Airplane]].iter().enumerate() {
            let top = y + row as i32 * (pill_h + gap);
            for (col, toggle) in pair.iter().enumerate() {
                let l = left + col as i32 * (col_w + gap);
                let r = if col == 0 { l + col_w } else { right };
                targets.push((Target::Toggle(*toggle), rect(l, top, r - more_w, top + pill_h)));
                targets.push((Target::ToggleMore(*toggle), rect(r - more_w, top, r, top + pill_h)));
            }
        }
        y += pill_h * 2 + gap + s(12);

        // Sliders share one track column so their ends line up.
        let row_h = s(36);
        let icon = s(36);
        let track_left = left + icon + s(8);
        let more = s(30);
        let track_right = right - more - s(12);
        if presence.brightness {
            targets.push((Target::Brightness, rect(track_left, y, track_right, y + row_h)));
            y += row_h;
        }
        let mid = y + row_h / 2;
        targets.push((Target::Mute, rect(left, y, left + icon, y + row_h)));
        targets.push((Target::Volume, rect(track_left, y, track_right, y + row_h)));
        targets.push((Target::SoundMore, square_left_of(right, mid, more)));
        y += row_h;

        if presence.media {
            y += s(12);
            let card = rect(left, y, right, y + s(64));
            let mid = (card.top + card.bottom) / 2;
            let button = s(32);
            let next = square_left_of(card.right - s(10), mid, button);
            let play = square_left_of(next.left - s(4), mid, button);
            let prev = square_left_of(play.left - s(4), mid, button);
            targets.push((Target::MediaOpen, rect(card.left, card.top, prev.left - s(4), card.bottom)));
            targets.push((Target::MediaPrev, prev));
            targets.push((Target::MediaPlayPause, play));
            targets.push((Target::MediaNext, next));
            out.media = Some(card);
            y = card.bottom;
        }
    } else {
        // Header: back button on the left, title beside it (painted from
        // the `Back` rect, so it needs no rect of its own).
        targets.push((Target::Back, rect(s(4), s(4), s(44), s(40))));
        y = s(44);
        if page == Page::Wifi && presence.wifi_password {
            out.summary = Some(rect(left, y, right, y + s(32)));
            y += s(36);
            targets.push((Target::WifiPassword, rect(left, y, right, y + s(36))));
            y += s(40);
            out.message = Some(rect(left, y, right, y + s(28)));
            y += s(28);
            targets.push((Target::WifiAutomatic, rect(left, y, right, y + s(32))));
            y += s(36);
            let mid = (left + right) / 2;
            targets.push((Target::WifiCancel, rect(left, y, mid - s(4), y + s(36))));
            targets.push((Target::WifiJoin, rect(mid + s(4), y, right, y + s(36))));
            y += s(36);
        } else if page == Page::Wifi {
            if presence.summary {
                out.summary = Some(rect(left, y, right, y + s(32)));
                y += s(32);
            }
            let rows = presence.network_count.min(MAX_NETWORK_ROWS) as i32;
            for n in 0..rows {
                let top = y + n * s(40);
                targets.push((Target::Network(n as usize), rect(left, top, right, top + s(36))));
            }
            if rows > 0 {
                y += (rows - 1) * s(40) + s(36);
            }
            y += s(8);
            if presence.wifi_connected {
                targets.push((Target::WifiLogin, rect(left, y, right, y + s(36))));
                y += s(44);
            }
            let gap = s(8);
            let w = (right - left - gap * 2) / 3;
            let buttons = [Target::WifiRefresh, Target::WifiAll, Target::WifiSaved];
            for (i, target) in buttons.into_iter().enumerate() {
                let l = left + i as i32 * (w + gap);
                let r = if i == 2 { right } else { l + w };
                targets.push((target, rect(l, y, r, y + s(32))));
            }
            y += s(32);
        } else {
            y += s(8);
            if page == Page::Battery {
                out.summary = Some(rect(left, y, right, y + s(28)*3));
                y += s(28)*3;
            }
            let limit = if page == Page::Battery { 1 } else { 8 };
            let n = presence.link_count.min(limit) as i32;
            for i in 0..n {
                let top = y + i * s(44);
                targets.push((Target::Link(i as usize), rect(left, top, right, top + s(40))));
            }
            if n > 0 {
                y += (n - 1) * s(44) + s(40);
            }
        }
    }

    if presence.message {
        out.message = Some(rect(left, y, right, y + s(32)));
        y += s(32);
    }

    if page == Page::Home {
        y += s(12);
        out.divider = Some(rect(left, y, right, y + s(1)));
        y += s(1) + s(12);
        let mid = y + s(32) / 2;
        let button = s(32);
        let power = square_left_of(right, mid, button);
        let lock = square_left_of(power.left - s(8), mid, button);
        let settings = square_left_of(lock.left - s(8), mid, button);
        out.battery = Some(rect(left, y, settings.left - s(8), y + s(32)));
        targets.push((Target::Battery, out.battery.unwrap()));
        targets.push((Target::Settings, settings));
        targets.push((Target::Lock, lock));
        targets.push((Target::Power, power));
        y += s(32);
    }

    y += pad;
    out.card.bottom = y;
    out.height = y;
    out.targets = targets;
    out
}

pub(crate) fn hit(layout: &PanelLayout, x: i32, y: i32) -> Option<Target> {
    layout
        .targets
        .iter()
        .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(t, _)| *t)
}

pub(crate) fn rect_of(layout: &PanelLayout, target: Target) -> Option<RECT> {
    layout.targets.iter().find(|(t, _)| *t == target).map(|(_, r)| *r)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DPIS: [u32; 5] = [96, 120, 144, 192, 240];
    const PAGES: [Page; 8] = [Page::Battery, Page::Home, Page::Wifi, Page::Bluetooth, Page::Theme, Page::Airplane, Page::Sound, Page::Power];
    const TOGGLES: [Toggle; 4] = [Toggle::Wifi, Toggle::Bluetooth, Toggle::Theme, Toggle::Airplane];

    fn full() -> Presence {
        Presence { brightness: true, media: true, message: true, summary: true, link_count: 8, network_count: 12, wifi_connected: true, wifi_password: false }
    }

    fn every_layout() -> Vec<(u32, Page, PanelLayout)> {
        let mut out = Vec::new();
        for dpi in DPIS {
            for page in PAGES {
                for presence in [Presence::default(), full()] {
                    out.push((dpi, page, layout(dpi, page, presence)));
                }
            }
        }
        out
    }

    fn disjoint(a: RECT, b: RECT) -> bool {
        a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top
    }

    #[test]
    fn wifi_login_and_password_controls_do_not_cover_network_rows() {
        for dpi in DPIS {
            let list = layout(dpi, Page::Wifi, full());
            assert!(rect_of(&list, Target::WifiLogin).is_some());
            let form = layout(dpi, Page::Wifi, Presence { wifi_password: true, ..Default::default() });
            assert!(form.height <= scaled(QS_MAX_HEIGHT, dpi));
            assert!(rect_of(&form, Target::Network(0)).is_none());
            let field = rect_of(&form, Target::WifiPassword).unwrap();
            let automatic = rect_of(&form, Target::WifiAutomatic).unwrap();
            assert!(disjoint(automatic, form.message.unwrap()));
            assert!(disjoint(automatic, rect_of(&form, Target::WifiJoin).unwrap()));
            assert_eq!(hit(&form, automatic.left + 1, automatic.top + 1), Some(Target::WifiAutomatic));
            assert!(disjoint(field, form.summary.unwrap()));
            assert!(disjoint(field, form.message.unwrap()));
            assert!(disjoint(rect_of(&form, Target::WifiJoin).unwrap(), rect_of(&form, Target::WifiCancel).unwrap()));
        }
    }

    #[test]
    fn no_two_targets_overlap() {
        for (dpi, page, l) in every_layout() {
            for (i, (ta, a)) in l.targets.iter().enumerate() {
                for (tb, b) in l.targets.iter().skip(i + 1) {
                    assert!(disjoint(*a, *b), "{ta:?} and {tb:?} overlap on {page:?} at {dpi} dpi");
                }
            }
        }
    }

    #[test]
    fn every_target_sits_inside_the_card() {
        for (dpi, page, l) in every_layout() {
            assert_eq!(l.card.bottom, l.height, "{page:?} at {dpi} dpi");
            for (t, r) in &l.targets {
                assert!(
                    r.left >= l.card.left && r.right <= l.card.right && r.top >= l.card.top && r.bottom <= l.card.bottom,
                    "{t:?} escapes the card on {page:?} at {dpi} dpi: {r:?} vs {:?}",
                    l.card
                );
            }
        }
    }

    #[test]
    fn hit_finds_each_target_at_its_centre() {
        for (dpi, page, l) in every_layout() {
            for (t, r) in &l.targets {
                let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                assert_eq!(hit(&l, cx, cy), Some(*t), "{page:?} at {dpi} dpi");
            }
        }
    }

    #[test]
    fn outside_and_gutters_hit_nothing() {
        for dpi in DPIS {
            let l = layout(dpi, Page::Home, Presence::default());
            assert_eq!(hit(&l, -10, -10), None);
            let left = rect_of(&l, Target::ToggleMore(Toggle::Wifi)).unwrap();
            let right = rect_of(&l, Target::Toggle(Toggle::Bluetooth)).unwrap();
            let gutter_x = (left.right + right.left) / 2;
            assert_eq!(hit(&l, gutter_x, (left.top + left.bottom) / 2), None, "gutter at {dpi} dpi");
        }
    }

    #[test]
    fn home_shrinks_when_brightness_and_media_are_absent() {
        for dpi in DPIS {
            let bare = layout(dpi, Page::Home, Presence::default()).height;
            let rich = layout(dpi, Page::Home, Presence { brightness: true, media: true, ..Default::default() }).height;
            assert_eq!(bare + scaled(36, dpi) + scaled(12, dpi) + scaled(64, dpi), rich, "at {dpi} dpi");
        }
    }

    #[test]
    fn nothing_ever_exceeds_the_maximum() {
        for (dpi, page, l) in every_layout() {
            assert!(l.height <= scaled(QS_MAX_HEIGHT, dpi), "{page:?} is {} at {dpi} dpi", l.height);
        }
    }

    #[test]
    fn toggle_text_ends_before_its_arrow() {
        for dpi in DPIS {
            let l = layout(dpi, Page::Home, full());
            for t in TOGGLES {
                let body = rect_of(&l, Target::Toggle(t)).unwrap();
                let more = rect_of(&l, Target::ToggleMore(t)).unwrap();
                assert!(body.right <= more.left, "{t:?} at {dpi} dpi");
            }
        }
    }

    #[test]
    fn network_rows_cap_at_six() {
        let l = layout(96, Page::Wifi, full());
        let rows = l.targets.iter().filter(|(t, _)| matches!(t, Target::Network(_))).count();
        assert_eq!(rows, MAX_NETWORK_ROWS);
    }

    #[test]
    fn wifi_summary_takes_no_room_when_empty() {
        for dpi in DPIS {
            let quiet = layout(dpi, Page::Wifi, Presence { network_count: 3, ..Default::default() });
            let said = layout(dpi, Page::Wifi, Presence { network_count: 3, summary: true, ..Default::default() });
            assert!(quiet.summary.is_none());
            assert_eq!(quiet.height + scaled(32, dpi), said.height, "at {dpi} dpi");
        }
    }

    #[test]
    fn bare_home_is_short() {
        let l = layout(96, Page::Home, Presence::default());
        assert_eq!(l.height, 16 + 112 + 12 + 36 + 12 + 1 + 12 + 32 + 16);
    }
}
