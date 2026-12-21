//! Scroll positions are in rows, including fractions of a row. A precision
//! touchpad can send many small deltas before moving even one pixel.
use super::{calendar, color, scaled, CalLayout, Canvas, Feed, Item, Target, MAX_ROWS, ROW_HEIGHT};
use windows::Win32::Foundation::{COLORREF, RECT};

#[derive(Default)]
pub(super) struct Scroll {
    pub offset: f32,
    grab: Option<i32>,
}

#[derive(Clone, Copy)]
pub(super) struct Track {
    pub bounds: RECT,
    top: i32,
    height: i32,
    travel: i32,
    max: f32,
}

impl Track {
    fn new(body: RECT, dpi: u32, count: usize, page: usize, offset: f32) -> Option<Self> {
        if count <= page {
            return None;
        }
        let bounds = RECT {
            left: body.right - scaled(8, dpi),
            right: body.right + scaled(8, dpi),
            ..body
        };
        let span = body.bottom - body.top;
        let height =
            ((span as f32 * page as f32 / count as f32).round() as i32).max(scaled(24, dpi));
        let travel = span - height;
        if travel <= 0 {
            return None;
        }
        let max = (count - page) as f32;
        let top = bounds.top + (travel as f32 * offset / max).round() as i32;
        Some(Self {
            bounds,
            top,
            height,
            travel,
            max,
        })
    }

    fn offset_at(&self, y: i32, grab: i32) -> f32 {
        (y - self.bounds.top - grab).clamp(0, self.travel) as f32 / self.travel as f32 * self.max
    }

    pub fn paint(self, c: &mut dyn Canvas, dpi: u32) {
        let level = calendar::glow(Target::Scrollbar);
        let width = scaled(2, dpi) + (scaled(4, dpi) as f32 * level).round() as i32;
        let left = (self.bounds.left + self.bounds.right - width) / 2;
        let thumb = RECT {
            left,
            right: left + width,
            top: self.top,
            bottom: self.top + self.height,
        };
        let tint = COLORREF(color::text_muted());
        if c.supports_alpha() && !groveshell_ui_kit::runtime::high_contrast() {
            c.fill_round_rect_alpha(thumb, width / 2, tint, 0.6 + 0.4 * level);
        } else {
            c.fill_round_rect(thumb, width / 2, COLORREF(color::text()));
        }
    }
}

impl Feed {
    pub(super) fn track(&self, l: &CalLayout) -> Option<Track> {
        if self.capacity > super::COLLAPSED && self.expansion.progress < 1.0 {
            return None;
        }
        Track::new(
            l.notif_body,
            l.dpi,
            self.items.len(),
            self.page(),
            self.scroll.offset,
        )
    }

    pub(super) fn wheel(&mut self, delta: i16) -> bool {
        if delta == 0 || self.scroll.grab.is_some() {
            return false;
        }
        if !self.expansion.expanded && self.items.len().min(self.capacity) > super::COLLAPSED {
            // The first downward gesture reveals the hidden rows.
            self.expansion.expanded = delta < 0;
            return self.expansion.expanded;
        }
        let max = self.items.len().saturating_sub(self.page()) as f32;
        let old = self.scroll.offset;
        self.scroll.offset = (old - f32::from(delta) / 120.0).clamp(0.0, max);
        self.scroll.offset != old
    }

    /// The same clipped rows drive hit-testing and both paint backends.
    pub(super) fn visible<'a>(&'a self, l: &CalLayout) -> impl Iterator<Item = (RECT, &'a Item)> {
        let body = l.notif_body;
        let h = scaled(ROW_HEIGHT, l.dpi);
        let y = body.top - (self.scroll.offset.fract() * h as f32).round() as i32;
        let right = self.track(l).map_or(body.right, |t| t.bounds.left);
        self.items
            .iter()
            .skip(self.scroll.offset as usize)
            .take(MAX_ROWS + 1)
            .enumerate()
            .filter_map(move |(i, item)| {
                let top = y + i as i32 * h;
                let bottom = top + h;
                (top < body.bottom && bottom > body.top).then_some((
                    RECT {
                        top,
                        bottom,
                        right,
                        ..body
                    },
                    item,
                ))
            })
    }

    pub(super) fn begin_drag(&mut self, l: &CalLayout, y: i32) -> bool {
        let Some(track) = self.track(l) else {
            return false;
        };
        let grab = if (track.top..track.top + track.height).contains(&y) {
            y - track.top
        } else {
            // Pressing the track moves the thumb directly under the pointer.
            self.scroll.offset = track.offset_at(y, track.height / 2);
            track.height / 2
        };
        self.scroll.grab = Some(grab);
        true
    }

    pub(super) fn drag(&mut self, l: &CalLayout, y: i32) -> bool {
        let Some(grab) = self.scroll.grab else {
            return false;
        };
        if let Some(track) = self.track(l) {
            self.scroll.offset = track.offset_at(y, grab);
        }
        true
    }

    pub(super) fn end_drag(&mut self) -> bool {
        self.scroll.grab.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_only_for_overflow_and_drag_reaches_both_ends() {
        for dpi in [96, 120, 144, 192, 240] {
            let body = RECT {
                top: 20,
                bottom: 20 + scaled(260, dpi),
                left: 0,
                right: 320,
            };
            assert!(Track::new(body, dpi, 5, 5, 0.0).is_none());
            let start = Track::new(body, dpi, 40, 5, 0.0).unwrap();
            let end = Track::new(body, dpi, 40, 5, 35.0).unwrap();
            assert_eq!(start.top, body.top);
            assert_eq!(end.top + end.height, body.bottom);
            assert_eq!(start.offset_at(-100, 4), 0.0);
            assert_eq!(start.offset_at(end.top + 4, 4), 35.0);
            assert_eq!(start.offset_at(body.bottom + 100, 4), 35.0);
        }
    }
}
