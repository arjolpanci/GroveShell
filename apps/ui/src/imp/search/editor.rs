//! Single-line editing for the overview's custom-drawn search field.
use std::ops::Range;

use windows::Win32::Foundation::{HGLOBAL, HWND};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor, IDC_HAND, IDC_IBEAM};

use super::super::{monitors::monitor_dpi, overview, state::STATE};
use super::panel;
use super::sections::SearchState;

const LIMIT: usize = 64;

#[derive(Clone, Debug, Default)]
pub(crate) struct Editor {
    // UTF-8 byte offsets, always on character boundaries.
    pub(super) caret: usize,
    pub(super) anchor: usize,
    pub(super) focused: bool,
    pub(crate) dragging: bool,
    pub(super) scroll_x: i32,
    high: Option<u16>,
}

impl Editor {
    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    fn place(&mut self, pos: usize, extend: bool) {
        self.focused = true;
        self.caret = pos;
        if !extend {
            self.anchor = pos;
        }
    }

    fn replace(&mut self, text: &mut String, input: &str) {
        let range = self.selection();
        let available = LIMIT - (text.chars().count() - text[range.clone()].chars().count());
        let insert: String = input
            .chars()
            .filter(|c| !c.is_control())
            .skip_while(|c| range.start == 0 && *c == ' ')
            .take(available)
            .collect();
        if !input.is_empty() && insert.is_empty() {
            return;
        }
        self.place(range.start + insert.len(), false);
        text.replace_range(range, &insert);
    }

    fn step(&self, text: &str, right: bool, word: bool) -> usize {
        if right {
            let tail = &text[self.caret..];
            if word {
                text.len()
                    - tail
                        .trim_start_matches(|c: char| !c.is_whitespace())
                        .trim_start()
                        .len()
            } else {
                self.caret + tail.chars().next().map_or(0, char::len_utf8)
            }
        } else {
            let head = &text[..self.caret];
            if word {
                head.trim_end()
                    .trim_end_matches(|c: char| !c.is_whitespace())
                    .len()
            } else {
                self.caret - head.chars().next_back().map_or(0, char::len_utf8)
            }
        }
    }

    fn delete(&mut self, text: &mut String, right: bool, word: bool) {
        if self.selection().is_empty() {
            self.anchor = self.step(text, right, word);
        }
        self.replace(text, "");
    }

    fn character(&mut self, text: &mut String, unit: u16) {
        let high = self.high.take();
        if (0xd800..=0xdbff).contains(&unit) {
            self.high = Some(unit);
            return;
        }
        let ch = if (0xdc00..=0xdfff).contains(&unit) {
            high.and_then(|h| char::decode_utf16([h, unit]).next()?.ok())
        } else {
            char::from_u32(unit.into())
        };
        if let Some(c) = ch.filter(|c| !c.is_control()) {
            self.replace(text, c.encode_utf8(&mut [0; 4]));
        }
    }
}

fn paste(owner: HWND) -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    // SAFETY: bound the read by both the allocation and the query limit.
    // Copy before unlocking, and close even if Unicode text is unavailable.
    unsafe {
        OpenClipboard(owner).ok()?;
        let text = GetClipboardData(13).ok().and_then(|handle| {
            let block = HGLOBAL(handle.0);
            let len = (GlobalSize(block) / 2).min(2 * LIMIT);
            let ptr = GlobalLock(block) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(ptr, len);
            let end = units
                .iter()
                .position(|u| matches!(*u, 0 | 10 | 13))
                .unwrap_or(len);
            let text = String::from_utf16_lossy(&units[..end]);
            let _ = GlobalUnlock(block);
            Some(text)
        });
        let _ = CloseClipboard();
        text.filter(|t| !t.is_empty())
    }
}

fn edit(monitor: &str, action: impl FnOnce(&mut Editor, &mut String)) {
    let changed = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        if !matches!(ov.mode, overview::OverviewMode::Live { .. }) {
            return None;
        }
        let SearchState {
            query,
            editor,
            show_all,
            scroll,
            selected,
            ..
        } = &mut ov.search;
        let old = query.clone();
        let before = (editor.anchor, editor.caret, editor.focused);
        action(editor, query);
        if *query == old {
            return (before != (editor.anchor, editor.caret, editor.focused)).then_some(!before.2 && editor.focused);
        }
        *show_all = false;
        *scroll = 0;
        *selected = 0;
        Some(true)
    });
    match changed {
        Some(true) => super::refresh(monitor),
        Some(false) => overview::repaint_chrome(monitor),
        None => {}
    }
}

pub(crate) fn on_char(monitor: &str, unit: u16) {
    edit(monitor, |editor, text| editor.character(text, unit));
}

fn held(key: VIRTUAL_KEY) -> bool {
    // SAFETY: reads the current message queue's key state.
    unsafe { GetKeyState(key.0 as i32) < 0 }
}

pub(crate) fn on_key(hwnd: HWND, monitor: &str, key: u16) -> bool {
    let ctrl = held(VK_CONTROL) && !held(VK_MENU);
    let shift = held(VK_SHIFT);
    let key = VIRTUAL_KEY(key);
    // Clipboard operations may dispatch messages. Keep STATE unborrowed.
    if ctrl && matches!(key, VK_C | VK_X) {
        let selected = STATE.with(|s| {
            let state = s.borrow();
            let search = &state.as_ref()?.overviews.get(monitor)?.search;
            let range = search.editor.selection();
            (!range.is_empty()).then(|| search.query[range].to_owned())
        });
        if let Some(selected) = selected {
            if super::copy_text(hwnd, &selected) && key == VK_X {
                edit(monitor, |e, t| {
                    if t[e.selection()] == selected {
                        e.replace(t, "");
                    }
                });
            }
        }
        return true;
    }
    if ctrl && key == VK_V {
        if let Some(input) = paste(hwnd) {
            edit(monitor, |e, t| e.replace(t, &input));
        }
        return true;
    }
    if ctrl && key == VK_A {
        edit(monitor, |e, t| {
            e.anchor = 0;
            e.place(t.len(), true);
        });
        return true;
    }
    if !matches!(
        key,
        VK_LEFT | VK_RIGHT | VK_HOME | VK_END | VK_BACK | VK_DELETE
    ) {
        return false;
    }
    let focused = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|st| st.overviews.get(monitor))
            .is_some_and(|ov| ov.search.is_active() || ov.search.editor.focused)
    });
    if !focused {
        return false;
    }
    edit(monitor, |e, t| {
        if matches!(key, VK_BACK | VK_DELETE) {
            e.delete(t, key == VK_DELETE, ctrl);
            return;
        }
        let range = e.selection();
        let pos = match key {
            VK_HOME => 0,
            VK_END => t.len(),
            VK_LEFT if !shift && !range.is_empty() => range.start,
            VK_RIGHT if !shift && !range.is_empty() => range.end,
            _ => e.step(t, key == VK_RIGHT, ctrl),
        };
        e.place(pos, shift);
    });
    true
}

pub(crate) fn mouse_down(monitor: &str, x: i32, y: i32) -> bool {
    let owner = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(monitor)?;
        if !matches!(ov.mode, overview::OverviewMode::Live { .. }) {
            return None;
        }
        let dpi = monitor_dpi(monitor);
        let query = panel::panel_layout(monitor, &ov.search).query;
        if x < query.left || x >= query.right || y < query.top || y >= query.bottom {
            return None;
        }
        let initial = !ov.search.is_active();
        let pos = panel::position_at(query, &mut ov.search, dpi, x);
        ov.search.editor.place(pos, held(VK_SHIFT));
        ov.search.editor.dragging = true;
        Some((ov.hwnd, initial))
    });
    let Some((owner, initial)) = owner else {
        return false;
    };
    // SAFETY: the live overview owns the field. Focus and capture can
    // re-enter the window procedure, so the state borrow ends above.
    unsafe {
        let _ = SetFocus(owner);
        SetCapture(owner);
    }
    if initial { super::refresh(monitor); } else { overview::repaint_chrome(monitor); }
    true
}

pub(crate) fn drag(monitor: &str, x: i32, release: bool) -> bool {
    let changed = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let search = &mut state.as_mut()?.overviews.get_mut(monitor)?.search;
        if !search.editor.dragging {
            return None;
        }
        search.editor.dragging = !release;
        let dpi = monitor_dpi(monitor);
        let query = panel::panel_layout(monitor, search).query;
        let pos = panel::position_at(query, search, dpi, x);
        let changed = pos != search.editor.caret;
        search.editor.place(pos, true);
        Some(changed)
    });
    let Some(changed) = changed else {
        return false;
    };
    if release {
        // SAFETY: pairs with SetCapture in mouse_down.
        unsafe {
            let _ = ReleaseCapture();
        }
    }
    if changed {
        overview::repaint_chrome(monitor);
    }
    true
}

pub(crate) fn hover(monitor: &str, x: i32, y: i32) -> bool {
    let hit = STATE.with(|s| {
        let mut state = s.borrow_mut();
        let search = &mut state.as_mut()?.overviews.get_mut(monitor)?.search;
        let dpi = monitor_dpi(monitor);
        if !search.is_active() && y < panel::top(dpi) {
            return None;
        }
        let layout = panel::panel_layout(monitor, search);
        let q = layout.query;
        if x >= q.left && x < q.right && y >= q.top && y < q.bottom {
            return Some((Some(IDC_IBEAM), false));
        }
        if !search.is_active() {
            return None;
        }
        if let Some(row) = panel::row_at(&layout, x, y) {
            if let Some(index) = search.rows().iter().position(|r| *r == row) {
                let changed = search.selected_row() != Some(row);
                search.selected = index;
                search.status_selected = row == super::sections::RowRef::FilesStatus;
                return Some((Some(IDC_HAND), changed));
            }
        }
        Some((None, false))
    });
    let Some((cursor, changed)) = hit else {
        return false;
    };
    if let Some(cursor) = cursor {
        // SAFETY: shared system cursors are owned by Windows.
        unsafe {
            if let Ok(cursor) = LoadCursorW(None, cursor) {
                SetCursor(cursor);
            }
        }
    }
    if changed {
        overview::repaint_chrome(monitor);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_backwards_then_replace_without_losing_the_suffix() {
        let mut editor = Editor::default();
        let mut text = String::from("file name.txt");
        editor.place(9, false);
        editor.place(5, true);
        assert_eq!(&text[editor.selection()], "name");
        editor.replace(&mut text, "list");
        assert_eq!(text, "file list.txt");
        assert_eq!(editor.selection(), 9..9);
    }

    #[test]
    fn shortcut_control_characters_do_not_replace_selection() {
        let mut editor = Editor::default();
        let mut text = String::from("Explorer");
        editor.place(text.len(), true);
        for unit in [1, 3, 8, 22, 24, 127] {
            editor.character(&mut text, unit);
        }
        assert_eq!(&text[editor.selection()], "Explorer");
        editor.delete(&mut text, false, false);
        assert!(text.is_empty());
    }

    #[test]
    fn supplementary_characters_are_inserted_and_deleted_whole() {
        let mut editor = Editor::default();
        let mut text = String::new();
        for unit in "a\u{1f4c1}b".encode_utf16() {
            editor.character(&mut text, unit);
        }
        assert_eq!(text.chars().count(), 3);
        editor.place(editor.step(&text, false, false), false);
        editor.delete(&mut text, false, false);
        assert_eq!(text, "ab");
        editor.delete(&mut text, true, false);
        assert_eq!(text, "a");
    }

    #[test]
    fn paste_respects_limit_after_replacing_a_selection() {
        let mut editor = Editor::default();
        let mut text = "a".repeat(LIMIT);
        editor.place(2, true);
        editor.replace(&mut text, "  xyz");
        assert_eq!(text.len(), LIMIT);
        assert!(text.starts_with("xya"));
    }

    #[test]
    fn ctrl_word_movement_and_deletion() {
        let mut editor = Editor::default();
        let mut text = String::from("file  explorer");
        editor.place(editor.step(&text, true, true), false);
        assert_eq!(editor.caret, 6);
        editor.delete(&mut text, false, true);
        assert_eq!(text, "explorer");
    }
}
