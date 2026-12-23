use super::{color, gpu, scaled, SearchState, RECT};
use groveshell_ui_kit::canvas::Canvas;
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;

const SIZE_PX: i32 = 16;

pub(super) fn stops(text: &str, dpi: u32, size: i32) -> Vec<(usize, i32)> {
    if text.is_empty() {
        return vec![(0, 0)];
    }
    if let Some(stops) = gpu::caret_stops(text, scaled(size, dpi) as f32) {
        return stops;
    }
    let mut stops = vec![(0, 0)];
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: the memory DC owns no font on exit. Each prefix fits the
    // UTF-16 buffer, which remains alive throughout measurement.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let font = groveshell_ui_kit::text::ui_font(size, dpi);
        let old = SelectObject(dc, font);
        let mut unit = 0;
        for (byte, ch) in text.char_indices() {
            unit += ch.len_utf16();
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &wide[..unit], &mut size);
            stops.push((byte + ch.len_utf8(), size.cx));
        }
        SelectObject(dc, old);
        let _ = DeleteObject(font);
        let _ = DeleteDC(dc);
    }
    stops
}

fn line(mut rect: RECT, state: &SearchState, dpi: u32) -> (RECT, Vec<(usize, i32)>) {
    rect.left += scaled(12, dpi);
    rect.right -= scaled(12, dpi);
    let mut stops = stops(&state.query, dpi, SIZE_PX);
    let caret = at(&stops, state.editor.caret);
    let width = (rect.right - rect.left - scaled(2, dpi)).max(1);
    // Keep the viewport fixed while clicking or dragging within a long line.
    let end = stops.last().map_or(0, |(_, x)| *x);
    let scroll = state
        .editor
        .scroll_x
        .min((end - width).max(0))
        .clamp((caret - width).max(0), caret.max(0));
    for (_, x) in &mut stops {
        *x += rect.left - scroll;
    }
    (rect, stops)
}

pub(super) fn at(stops: &[(usize, i32)], index: usize) -> i32 {
    stops
        .iter()
        .find(|(i, _)| *i == index)
        .map_or(0, |(_, x)| *x)
}

pub(crate) fn position_at(rect: RECT, state: &mut SearchState, dpi: u32, x: i32) -> usize {
    let (clip, stops) = line(rect, state, dpi);
    state.editor.scroll_x = clip.left - stops[0].1;
    stops
        .into_iter()
        .min_by_key(|(_, px)| (px - x).abs())
        .map_or(0, |(i, _)| i)
}

pub(crate) fn paint_query(canvas: &mut impl Canvas, rect: RECT, state: &SearchState, dpi: u32) {
    let (clip, stops) = line(rect, state, dpi);
    let editor = &state.editor;
    let caret = at(&stops, editor.caret);
    let anchor = at(&stops, editor.anchor);
    let mid = (rect.top + rect.bottom) / 2;
    let mark = RECT {
        left: caret.min(anchor),
        right: caret.max(anchor),
        top: mid - scaled(11, dpi),
        bottom: mid + scaled(11, dpi),
    };
    let bounds = RECT {
        left: stops[0].1,
        right: clip.right + 65536,
        ..clip
    };
    let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
    canvas.push_clip(clip);
    canvas.set_font_size(SIZE_PX);
    if state.query.is_empty() {
        canvas.set_text_color(COLORREF(color::text_muted()));
        canvas.text(bounds, "Type to search", flags);
    } else {
        canvas.set_text_color(COLORREF(color::text()));
        canvas.text(bounds, &state.query, flags);
    }
    if caret != anchor {
        canvas.push_clip(mark);
        canvas.fill_rect(mark, COLORREF(color::accent()));
        canvas.set_text_color(COLORREF(color::accent_text()));
        canvas.text(bounds, &state.query, flags);
        canvas.pop_clip();
    } else if editor.focused {
        canvas.fill_rect(
            RECT {
                right: caret + scaled(2, dpi),
                ..mark
            },
            COLORREF(color::accent()),
        );
    }
    canvas.pop_clip();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_testing_uses_painted_stops_at_multiple_scales() {
        for dpi in [96, 144, 192] {
            let rect = RECT {
                left: 100,
                right: 750,
                top: 0,
                bottom: 60,
            };
            let mut state = SearchState {
                query: "Explorer".into(),
                ..Default::default()
            };
            let (_, stops) = line(rect, &state, dpi);
            assert!(stops[1].1 > stops[0].1);
            for (pos, x) in stops {
                assert_eq!(position_at(rect, &mut state, dpi, x), pos);
            }
        }
    }

    #[test]
    fn releasing_a_click_on_a_scrolled_query_keeps_the_same_position() {
        let rect = RECT {
            left: 0,
            right: 200,
            top: 0,
            bottom: 44,
        };
        let mut state = SearchState {
            query: "W".repeat(64),
            ..Default::default()
        };
        state.editor.caret = state.query.len();
        let pos = position_at(rect, &mut state, 96, 90);
        assert!(pos > 0 && pos < state.query.len());
        state.editor.caret = pos;
        assert_eq!(position_at(rect, &mut state, 96, 90), pos);
    }
}
