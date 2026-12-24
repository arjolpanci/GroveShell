//! The search panel's geometry and drawing.
//!
//! Geometry is a pure function of the screen area, DPI and search state,
//! so drawing, clicks and the keyboard can never disagree about which row
//! is where.

use std::path::Path;
use std::rc::Rc;

use groveshell_search_core::rank::Kind;
use groveshell_ui_kit::canvas::{Canvas, D2DCanvas};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;

use super::super::app_icons::{self, AppIcon};
use super::super::design::color;
use super::super::gpu;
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
    pub(crate) actions: Vec<RECT>,
    pub(crate) panel: RECT,
    /// The search box line.
    pub(crate) query: RECT,
    pub(crate) message: Option<(RECT, &'static str)>,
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
    let mut actions = Vec::new();
    let mut rows = Vec::new();
    let mut previous_group = None;
    let row_rect = |y: i32, h: i32| RECT { left: left + s(PAD), top: y, right: right - s(PAD), bottom: y + h };

    let message = if state.is_active() && !state.show_all && state.sections.best.is_none() && (state.query.len() > 0 || state.sections.groups.is_empty())
        && y + s(ROW_HEIGHT) + s(PAD) <= max_bottom
    {
        let text = if state.query.is_empty() { "Type to find apps, files and settings" } else { match state.sections.files_state {
            FilesState::Pending => "Searching…",
            FilesState::Ready => "No results found",
            _ => "No matches in apps, settings, windows or commands",
        }};
        let rect = row_rect(y, s(ROW_HEIGHT));
        y = rect.bottom;
        Some((rect, text))
    } else {
        None
    };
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
        if row == RowRef::Best && matches!(state.hit(row).map(|h| &h.target), Some(Target::Launch(_)))
            && y + s(36 + PAD) <= max_bottom {
            let band = row_rect(y, s(36));
            let w = (band.right - band.left) / 3;
            for i in 0..3 {
                actions.push(RECT { left: band.left + i*w, right: band.left + (i+1)*w, ..band });
            }
            y = band.bottom;
        }
        if group.is_some() {
            previous_group = group;
        }
    }
    let panel = RECT { left, top, right, bottom: y + s(PAD) };
    PanelLayout { actions, panel, query, message, labels, rows }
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
pub(crate) fn panel_layout(monitor: &str, state: &SearchState) -> PanelLayout {
    let (area, y, dpi) = super::super::overview::layout_input(monitor).map(|input| {
        use super::super::overview_layout::{layout_for_state, ControlsState};
        let picker = layout_for_state(ControlsState::WindowPicker, &input);
        let area = RECT { left: 0, top: 0, right: input.monitor.width() as i32, bottom: input.monitor.height() as i32 };
        (area, picker.search_entry.top.round() as i32 + scaled(TOP_GAP, input.dpi), input.dpi)
    }).unwrap_or_else(|| (RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, top(96), 96));
    panel_layout_in(area, y, dpi, state)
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
        Kind::Setting => groveshell_ui_kit::glyph::SETTINGS,
        Kind::File => groveshell_ui_kit::glyph::DOCUMENT,
        Kind::Folder => groveshell_ui_kit::glyph::FOLDER,
        Kind::App | Kind::Window => groveshell_ui_kit::glyph::OVERVIEW,
    }
}

fn d2d(r: RECT) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left as f32, top: r.top as f32, right: r.right as f32, bottom: r.bottom as f32 }
}

mod field;
pub(crate) use field::position_at;

pub(crate) fn paint_panel(ctx: &ID2D1DeviceContext, layout: &PanelLayout, state: &SearchState, dpi: u32) {
    paint_results(&mut D2DCanvas::new(ctx, dpi), layout, state, dpi, |hit, rect| {
        let Some(icon) = icon_for(hit) else { return false };
        icon.draw(ctx, d2d(rect));
        true
    });
}

fn best_subtitle(hit: &Hit) -> String {
    let kind = kind_name(hit.kind);
    if hit.subtitle.is_empty() || hit.subtitle == kind {
        kind.to_owned()
    } else {
        format!("{kind} · {}", hit.subtitle)
    }
}

/// Both backends use the same text, grouping, and selection. The fallback
/// can draw type glyphs without resolving shell icons during a repaint.
pub(crate) fn paint_results(
    c: &mut impl Canvas,
    layout: &PanelLayout,
    state: &SearchState,
    dpi: u32,
    mut draw_icon: impl FnMut(&Hit, RECT) -> bool,
) {
    let s = |v| scaled(v, dpi);
    let flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    let inset = |r: RECT| RECT { left: r.left + s(12), right: r.right - s(12), ..r };
    c.fill_round_rect(layout.panel, s(CORNER), COLORREF(color::surface_raised()));
    field::paint_query(c, layout.query, state, dpi);
    if !layout.rows.is_empty() || layout.message.is_some() {
        let line = RECT { top: layout.query.bottom - 1, bottom: layout.query.bottom, ..layout.query };
        c.fill_round_rect_alpha(line, 0, COLORREF(color::stroke()), 0.4);
    }
    c.set_text_color(COLORREF(color::text_muted()));
    if let Some((rect, message)) = layout.message {
        c.set_font_size(13);
        c.text(inset(rect), message, flags);
    }
    c.set_font_size(11);
    for (kind, r) in &layout.labels {
        let label = match (state.query.is_empty(), kind) {
            (true, Kind::App) => "FREQUENT APPS",
            (true, Kind::File) => "RECENT FILES THIS SESSION",
            _ => label_text(*kind),
        };
        c.text(inset(*r), label, flags);
    }
    if let Some(Target::Launch(path)) = state.sections.best.as_ref().map(|h| &h.target) {
        let pinned = super::super::dock::pinned_paths().contains(path);
        let pin = if pinned { "Unpin from dock" } else { "Pin to dock" };
        c.set_font_size(12);
        c.set_text_color(COLORREF(color::action_text()));
        for (r, label) in layout.actions.iter().zip(["Open", pin, "Open file location"]) {
            c.text(inset(*r), label, flags | windows::Win32::Graphics::Gdi::DT_CENTER);
        }
    }
    let selected = state.selected_row();
    for (row, r) in &layout.rows {
        let active = selected == Some(*row);
        if active {
            c.fill_round_rect_alpha(*r, s(6), COLORREF(color::accent()), 0.9);
        }
        let fg = COLORREF(if active { color::accent_text() } else { color::text() });
        let muted = COLORREF(if active { color::accent_text() } else { color::text_muted() });
        let mut text = inset(*r);
        if matches!(row, RowRef::ShowAll | RowRef::FilesStatus) {
            c.set_text_color(if active { fg } else { COLORREF(color::action_text()) });
            c.set_font_size(13);
            if *row == RowRef::ShowAll {
                c.text(text, &format!("Show all {} files ›", group_thousands(state.sections.files_total)), flags);
            } else {
                c.text(text, status_text(state.sections.files_state), flags);
            }
            continue;
        }
        let Some(hit) = state.hit(*row) else { continue };
        let best = *row == RowRef::Best;
        let size = s(if best { BEST_ICON } else { ICON });
        let top = r.top + (r.bottom - r.top - size) / 2;
        let icon = RECT { left: text.left, top, right: text.left + size, bottom: top + size };
        c.set_text_color(fg);
        if !draw_icon(hit, icon) {
            let pad = size / 10;
            c.glyph(RECT { top: top + pad, bottom: icon.bottom - pad, ..icon }, glyph_for(hit));
        }
        text.left = icon.right + s(10);
        if best {
            let mid = (r.top + r.bottom) / 2 + s(2);
            c.set_font_size(17);
            let title = RECT { top: mid - s(24), bottom: mid, ..text };
            c.text(title, &hit.title, flags);
            underline(c, title, hit, state, dpi, 17, fg);
            c.set_font_size(12);
            c.set_text_color(muted);
            c.text(RECT { top: mid, bottom: mid + s(18), ..text }, &best_subtitle(hit), flags);
        } else {
            let show_detail = !hit.subtitle.is_empty() && hit.subtitle != kind_name(hit.kind);
            let split = if show_detail { text.left + (text.right - text.left) * 11 / 20 } else { text.right };
            c.set_font_size(13);
            let title = RECT { right: split, ..text };
            c.text(title, &hit.title, flags);
            underline(c, title, hit, state, dpi, 13, fg);
            if show_detail {
                c.set_font_size(12);
                c.set_text_color(muted);
                c.text(RECT { left: split + s(8), ..text }, &hit.subtitle, flags | DT_RIGHT);
            }
        }
    }
}

fn underline(c: &mut impl Canvas, r: RECT, hit: &Hit, state: &SearchState, dpi: u32, size: i32, fg: COLORREF) {
    if state.query.is_empty() || hit.title.len() > 256 { return; }
    let title = hit.title.to_lowercase();
    // Only reuse byte offsets if case mapping preserved the original boundaries.
    if !title.char_indices().map(|(i,_)| i).eq(hit.title.char_indices().map(|(i,_)| i))
        || title.len() != hit.title.len() { return; }
    let mut stops = None;
    for word in state.query.to_lowercase().split_whitespace().take(8) {
        let Some(start) = title.find(word) else { continue };
        let xs = stops.get_or_insert_with(|| field::stops(&hit.title, dpi, size));
        let left = r.left + field::at(xs, start);
        let right = r.left + field::at(xs, start + word.len());
        let top = (r.top + r.bottom + scaled(size, dpi)) / 2;
        if left < right && right <= r.right {
            c.fill_round_rect_alpha(RECT { left, right, top, bottom: top + scaled(1,dpi) }, 0, fg, 0.85);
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
    fn best_match_names_its_kind_only_once() {
        let mut app = hit(Kind::App, "Docker Desktop", 40.0);
        app.subtitle = "App".into();
        assert_eq!(best_subtitle(&app), "App");
        let mut file = hit(Kind::File, "notes.txt", 40.0);
        file.subtitle = "Documents".into();
        assert_eq!(best_subtitle(&file), "File · Documents");
    }

    #[test]
    fn empty_results_explain_the_state_without_adding_a_hit_target() {
        let mut state = SearchState { query: "unknown".into(), ..Default::default() };
        for dpi in [96, 144, 192] {
            for status in [FilesState::Pending, FilesState::Ready, FilesState::Off] {
                state.begin_query(Vec::new(), status);
                let layout = panel_layout_in(AREA, 40, dpi, &state);
                let (r, text) = layout.message.unwrap();
                assert_eq!(text.starts_with("Searching"), status == FilesState::Pending);
                assert!(r.top >= layout.query.bottom && r.bottom <= layout.panel.bottom);
                assert_eq!(row_at(&layout, r.left + 5, r.top + 5), None);
                assert!(layout.labels.iter().all(|(_, label)| !overlaps(label, &r)));
                assert!(layout.rows.iter().all(|(_, row)| !overlaps(row, &r)));
            }
        }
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
    fn shortcut_actions_fit_between_hit_rows() {
        let mut state = full_state();
        state.sections.best.as_mut().unwrap().target = Target::Launch("app.lnk".into());
        for dpi in [96, 144, 192] {
            let l = panel_layout_in(RECT { right: 1920, bottom: 1080, ..Default::default() }, 0, dpi, &state);
            assert_eq!(l.actions.len(), 3);
            assert!(l.actions.iter().all(|r| l.rows.iter().all(|(_, row)| !overlaps(r, row))));
        }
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
