//! The search panel's geometry and drawing.
//!
//! Geometry is a pure function of the screen area, DPI and search state,
//! so drawing, clicks and the keyboard can never disagree about which row
//! is where.

use std::path::Path;
use std::rc::Rc;

use groveshell_search_core::rank::Kind;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;

use super::super::app_icons::{self, AppIcon};
use super::super::design::color;
use super::super::gpu::{self, TextAlign};
use super::super::state::scaled;
use super::sections::{FilesState, RowRef, SearchState};
use super::{Hit, Target};

/// 96-DPI metrics.
const MAX_WIDTH: i32 = 720;
const SIDE_MARGIN: i32 = 24;
const BOTTOM_MARGIN: i32 = 16;
const PAD: i32 = 8;
const QUERY_HEIGHT: i32 = 44;
const LABEL_HEIGHT: i32 = 24;
const ROW_HEIGHT: i32 = 36;
const BEST_HEIGHT: i32 = 64;
const ICON: i32 = 22;
const BEST_ICON: i32 = 40;
const CORNER: i32 = 10;

#[derive(Clone, Debug, Default)]
pub(crate) struct PanelLayout {
    pub(crate) panel: RECT,
    /// The search box line.
    pub(crate) query: RECT,
    /// Section headings ("APPS").
    pub(crate) labels: Vec<(Kind, RECT)>,
    /// Every row that fits, top to bottom.
    pub(crate) rows: Vec<(RowRef, RECT)>,
}

#[cfg(test)]
fn scaled_pad(dpi: u32) -> i32 {
    scaled(PAD, dpi)
}

/// Lays the panel out inside `area` (the monitor, in overview client
/// coordinates), starting `top` px down. Rows that would run past the
/// bottom of `area` are left out; for the full file list, rows start at
/// `state.scroll`.
pub(crate) fn panel_layout_in(area: RECT, top: i32, dpi: u32, state: &SearchState) -> PanelLayout {
    let s = |v: i32| scaled(v, dpi);
    let width = s(MAX_WIDTH).min(area.right - area.left - 2 * s(SIDE_MARGIN)).max(s(200));
    let left = (area.left + area.right) / 2 - width / 2;
    let right = left + width;
    let max_bottom = area.bottom - s(BOTTOM_MARGIN);

    let query = RECT { left: left + s(PAD), top: top + s(PAD), right: right - s(PAD), bottom: top + s(PAD) + s(QUERY_HEIGHT) };
    let mut y = query.bottom;
    let mut labels = Vec::new();
    let mut rows = Vec::new();
    let mut previous_group = None;
    let row_rect = |y: i32, h: i32| RECT { left: left + s(PAD), top: y, right: right - s(PAD), bottom: y + h };

    for row in state.rows().into_iter().skip(state.scroll) {
        let group = match row {
            RowRef::Group(g, _) => Some(g),
            RowRef::ShowAll | RowRef::FilesStatus => previous_group.or_else(|| file_group(state)),
            _ => None,
        };
        let label = match (row, group) {
            (RowRef::Group(g, _), _) if previous_group != Some(g) => state.sections.groups.get(g).map(|(k, _)| *k),
            (RowRef::FilesStatus, _) => Some(Kind::File),
            _ => None,
        };
        let height = if row == RowRef::Best { s(BEST_HEIGHT) } else { s(ROW_HEIGHT) };
        let needed = height + label.map_or(0, |_| s(LABEL_HEIGHT));
        if y + needed + s(PAD) > max_bottom {
            break;
        }
        if let Some(kind) = label {
            labels.push((kind, row_rect(y, s(LABEL_HEIGHT))));
            y += s(LABEL_HEIGHT);
        }
        rows.push((row, row_rect(y, height)));
        y += height;
        if group.is_some() {
            previous_group = group;
        }
    }
    let panel = RECT { left, top, right, bottom: y + s(PAD) };
    PanelLayout { panel, query, labels, rows }
}

/// Gap between the top bar and the search box (96 DPI).
const TOP_GAP: i32 = 14;

/// Height of the search box with no results under it: the band the
/// overview's layout reserves for it.
pub(crate) fn empty_height(dpi: u32) -> i32 {
    scaled(PAD * 2 + QUERY_HEIGHT, dpi)
}

/// Where the search box starts, below the top bar.
pub(crate) fn top(dpi: u32) -> i32 {
    scaled(super::super::state::bar_height_config() + TOP_GAP, dpi)
}

/// [`panel_layout_in`] for the overview on `monitor`, whose window covers
/// the whole monitor.
pub(crate) fn panel_layout(monitor: &str, dpi: u32, state: &SearchState) -> PanelLayout {
    let area = super::super::monitors::monitors_sorted_by_x()
        .iter()
        .find(|m| m.device_name == monitor)
        .map(|m| RECT { left: 0, top: 0, right: m.rect.right - m.rect.left, bottom: m.rect.bottom - m.rect.top })
        .unwrap_or(RECT { left: 0, top: 0, right: 1920, bottom: 1080 });
    panel_layout_in(area, top(dpi), dpi, state)
}

fn file_group(state: &SearchState) -> Option<usize> {
    state.sections.groups.iter().position(|(k, _)| *k == Kind::File)
}

/// The row under `(x, y)`, if any.
pub(crate) fn row_at(layout: &PanelLayout, x: i32, y: i32) -> Option<RowRef> {
    layout.rows.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(row, _)| *row)
}


fn label_text(kind: Kind) -> &'static str {
    match kind {
        Kind::App => "APPS",
        Kind::Setting => "SETTINGS",
        Kind::File | Kind::Folder => "FILES",
        Kind::Window => "OPEN WINDOWS",
        Kind::Command => "COMMANDS",
    }
}

/// The row shown in place of file results when file search can't answer.
pub(crate) fn status_text(state: FilesState) -> &'static str {
    match state {
        FilesState::Off => "Turn on file search",
        FilesState::NeedsInstalledCopy => "File search runs from the installed copy",
        FilesState::NeedsUpdate => "File search needs updating — open Settings",
        FilesState::Pending | FilesState::Ready => "",
    }
}

/// The icon to draw for a hit, from the shell, cached by `app_icons`.
fn icon_for(hit: &Hit) -> Option<Rc<AppIcon>> {
    if let Some(key) = &hit.icon_key {
        return if key.starts_with("shell:") { app_icons::for_parsing_name(key) } else { app_icons::for_path(Path::new(key)) };
    }
    match &hit.target {
        Target::Window(hwnd) => {
            let mut pid = 0u32;
            // SAFETY: a stale handle yields pid 0, which `for_window` copes with.
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                    windows::Win32::Foundation::HWND(*hwnd as *mut std::ffi::c_void),
                    Some(&mut pid),
                );
            }
            app_icons::for_window(*hwnd, pid)
        }
        Target::File(path) => match file_icon_source(path) {
            FileIcon::Own => app_icons::for_path(path),
            FileIcon::Type(ext) => app_icons::for_file_type(ext.as_deref(), hit.kind == Kind::Folder),
        },
        _ => None,
    }
}

/// Where a file result's icon comes from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FileIcon {
    /// The file's own icon, read from the file (programs and icon files).
    Own,
    /// The generic icon for the extension (`None`: no extension), which
    /// needs no disk or network access.
    Type(Option<String>),
}

/// Only files that carry their icon inside themselves are asked for it.
/// A shortcut's icon would mean resolving its target, which can wait on a
/// network share, and this runs on the UI thread while painting.
pub(crate) fn file_icon_source(path: &Path) -> FileIcon {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    match ext.as_deref() {
        Some("exe" | "ico") => FileIcon::Own,
        _ => FileIcon::Type(ext),
    }
}

/// Settings and commands have no shell icon; they get a glyph.
fn glyph_for(hit: &Hit) -> &'static str {
    match hit.kind {
        Kind::Command => groveshell_ui_kit::glyph::STARTUP,
        _ => groveshell_ui_kit::glyph::SETTINGS,
    }
}

fn d2d(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
}

pub(super) fn query_band(dpi: u32) -> std::ops::Range<i32> {
    let y = top(dpi) + scaled(PAD, dpi);
    y..y + scaled(QUERY_HEIGHT, dpi)
}

mod field;
pub(crate) use field::{paint_query, position_at};

pub(crate) fn paint_panel(ctx: &ID2D1DeviceContext, layout: &PanelLayout, state: &SearchState, dpi: u32) {
    let s = |v: i32| scaled(v, dpi);
    let px = |v: i32| scaled(v, dpi) as f32;
    gpu::fill_rounded_rect(ctx, d2d(layout.panel), px(CORNER), color::surface_raised());

    paint_query(&mut super::super::canvas::D2DCanvas::new(ctx, dpi), layout.query, state, dpi);
    if !layout.rows.is_empty() {
        let line = RECT { top: layout.query.bottom - 1, bottom: layout.query.bottom, ..layout.query };
        gpu::fill_rect_alpha(ctx, d2d(line), color::stroke(), 0.4);
    }

    for (kind, r) in &layout.labels {
        let mut r = *r;
        r.left += s(12);
        gpu::draw_text_aligned(ctx, d2d(r), label_text(*kind), color::text_muted(), px(11), TextAlign::Leading, true, "Segoe UI Semibold");
    }

    let selected = state.selected_row();
    for (row, r) in &layout.rows {
        let is_selected = selected == Some(*row);
        if is_selected {
            gpu::fill_rounded_rect_alpha(ctx, d2d(*r), px(6), color::accent(), 0.9);
        }
        let fg = if is_selected { color::accent_text() } else { color::text() };
        let muted = if is_selected { color::accent_text() } else { color::text_muted() };
        let mut text_rect = *r;
        text_rect.left += s(12);
        text_rect.right -= s(12);

        match row {
            RowRef::ShowAll => {
                let label = format!("Show all {} files ›", group_thousands(state.sections.files_total));
                gpu::draw_text_aligned(ctx, d2d(text_rect), &label, if is_selected { fg } else { color::accent() }, px(13), TextAlign::Leading, true, "Segoe UI");
                continue;
            }
            RowRef::FilesStatus => {
                gpu::draw_text_aligned(ctx, d2d(text_rect), status_text(state.sections.files_state), if is_selected { fg } else { color::accent() }, px(13), TextAlign::Leading, true, "Segoe UI");
                continue;
            }
            _ => {}
        }
        let Some(hit) = state.hit(*row) else { continue };
        let best = *row == RowRef::Best;
        let icon_size = if best { s(BEST_ICON) } else { s(ICON) };
        let icon_top = r.top + ((r.bottom - r.top) - icon_size) / 2;
        let icon_rect = RECT { left: text_rect.left, top: icon_top, right: text_rect.left + icon_size, bottom: icon_top + icon_size };
        match icon_for(hit) {
            Some(icon) => icon.draw(ctx, d2d(icon_rect)),
            None => gpu::draw_text_in_font(ctx, d2d(icon_rect), glyph_for(hit), fg, icon_size as f32 * 0.8, true, "Segoe Fluent Icons"),
        }
        text_rect.left = icon_rect.right + s(10);

        if best {
            let mid = (r.top + r.bottom) / 2;
            let title = RECT { bottom: mid + s(2), ..text_rect };
            let sub = RECT { top: mid + s(2), ..text_rect };
            gpu::draw_text_aligned(ctx, d2d(title), &hit.title, fg, px(17), TextAlign::Leading, true, "Segoe UI Semibold");
            let subtitle = if hit.subtitle.is_empty() { kind_name(hit.kind).to_string() } else { format!("{} · {}", kind_name(hit.kind), hit.subtitle) };
            gpu::draw_text_aligned(ctx, d2d(sub), &subtitle, muted, px(12), TextAlign::Leading, true, "Segoe UI");
        } else {
            // Title on the left, subtitle (folder, breadcrumb) right-aligned
            // in what is left, both cut with an ellipsis.
            let split = text_rect.left + (text_rect.right - text_rect.left) * 11 / 20;
            let title = RECT { right: split, ..text_rect };
            let sub = RECT { left: split + s(8), ..text_rect };
            gpu::draw_text_aligned(ctx, d2d(title), &hit.title, fg, px(13), TextAlign::Leading, true, "Segoe UI");
            gpu::draw_text_aligned(ctx, d2d(sub), &hit.subtitle, muted, px(12), TextAlign::Trailing, true, "Segoe UI");
        }
    }
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::App => "App",
        Kind::Setting => "Setting",
        Kind::File => "File",
        Kind::Folder => "Folder",
        Kind::Window => "Window",
        Kind::Command => "Command",
    }
}

/// `2418` → `2,418`.
pub(crate) fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imp::search::sections::{build_sections, FilesState, SearchState};
    use crate::imp::search::{Hit, Target};
    use groveshell_search_core::rank::Kind;
    use std::path::PathBuf;

    fn hit(kind: Kind, title: &str, score: f32) -> Hit {
        Hit { kind, title: title.into(), subtitle: "sub".into(), target: Target::File(PathBuf::from(title)), score, icon_key: None }
    }

    fn full_state() -> SearchState {
        let mut hits: Vec<Hit> = (0..6).map(|i| hit(Kind::App, &format!("a{i}"), 40.0 - i as f32)).collect();
        hits.extend((0..4).map(|i| hit(Kind::Setting, &format!("s{i}"), 30.0 - i as f32)));
        hits.extend((0..4).map(|i| hit(Kind::Window, &format!("w{i}"), 10.0 - i as f32)));
        hits.extend((0..3).map(|i| hit(Kind::Command, &format!("c{i}"), 5.0 - i as f32)));
        let files = (0..5).map(|i| hit(Kind::File, &format!("f{i}"), 20.0 - i as f32)).collect();
        SearchState { query: "q".into(), sections: build_sections(hits, files, 900, FilesState::Ready), ..SearchState::default() }
    }

    const AREA: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };

    fn overlaps(a: &RECT, b: &RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    #[test]
    fn panel_rows_never_overlap_and_fit_the_screen() {
        for dpi in [96, 144, 192] {
            let area = RECT { right: AREA.right * dpi as i32 / 96, bottom: AREA.bottom * dpi as i32 / 96, ..AREA };
            let l = panel_layout_in(area, 40, dpi, &full_state());
            let mut rects: Vec<RECT> = l.rows.iter().map(|(_, r)| *r).collect();
            rects.extend(l.labels.iter().map(|(_, r)| *r));
            rects.push(l.query);
            for (i, a) in rects.iter().enumerate() {
                assert!(a.left >= l.panel.left && a.right <= l.panel.right && a.top >= l.panel.top && a.bottom <= l.panel.bottom);
                for b in &rects[i + 1..] {
                    assert!(!overlaps(a, b), "{a:?} overlaps {b:?} at {dpi} dpi");
                }
            }
            assert!(l.panel.bottom <= area.bottom && l.panel.left >= area.left && l.panel.right <= area.right);
        }
    }

    #[test]
    fn every_row_gets_a_rect_on_a_roomy_screen() {
        let state = full_state();
        let l = panel_layout_in(AREA, 40, 96, &state);
        assert_eq!(l.rows.len(), state.rows().len());
        assert_eq!(l.rows[0].0, RowRef::Best);
        let best_h = l.rows[0].1.bottom - l.rows[0].1.top;
        let row_h = l.rows[1].1.bottom - l.rows[1].1.top;
        assert!(best_h > row_h);
    }

    #[test]
    fn a_short_screen_drops_rows_from_the_bottom() {
        let state = full_state();
        let short = RECT { bottom: 400, ..AREA };
        let l = panel_layout_in(short, 40, 96, &state);
        assert!(l.rows.len() < state.rows().len());
        assert_eq!(l.rows[0].0, RowRef::Best);
    }

    #[test]
    fn an_empty_query_is_just_the_search_box() {
        let l = panel_layout_in(AREA, 40, 96, &SearchState::default());
        assert!(l.rows.is_empty() && l.labels.is_empty());
        assert_eq!(l.panel.bottom, l.query.bottom + scaled_pad(96));
    }

    #[test]
    fn grouped_results_scroll_under_a_fixed_query_field() {
        let mut state = full_state();
        let area = RECT { bottom: 320, ..AREA };
        let first = panel_layout_in(area, 40, 96, &state);
        state.scroll = 3;
        let next = panel_layout_in(area, 40, 96, &state);
        assert_eq!(first.query, next.query);
        assert_eq!(next.rows[0].0, state.rows()[3]);
    }

    #[test]
    fn show_all_starts_at_the_scroll_position() {
        let mut state = SearchState { query: "q".into(), show_all: true, scroll: 10, ..SearchState::default() };
        state.all_files = (0..100).map(|i| hit(Kind::File, &format!("f{i}"), 1.0)).collect();
        let l = panel_layout_in(AREA, 40, 96, &state);
        assert_eq!(l.rows[0].0, RowRef::AllFile(10));
        assert!(l.rows.len() < 90);
    }

    #[test]
    fn shortcut_files_get_the_generic_icon() {
        // A shortcut's own icon comes from its target, which may sit on a
        // share that is offline: asking for it on the UI thread could hang
        // the shell. Shortcuts found as files (Recent is full of them) get
        // the generic icon for their type.
        assert_eq!(file_icon_source(std::path::Path::new(r"C:\Users\me\Recent\report.lnk")), FileIcon::Type(Some("lnk".into())));
        assert_eq!(file_icon_source(std::path::Path::new(r"D:\Tools\app.exe")), FileIcon::Own);
        assert_eq!(file_icon_source(std::path::Path::new(r"D:\notes")), FileIcon::Type(None));
    }

    #[test]
    fn row_at_finds_the_row_under_a_point() {
        let state = full_state();
        let l = panel_layout_in(AREA, 40, 96, &state);
        let (row, r) = l.rows[2];
        assert_eq!(row_at(&l, (r.left + r.right) / 2, (r.top + r.bottom) / 2), Some(row));
        assert_eq!(row_at(&l, 5, 5), None);
    }
}
