//! The layout belongs to the foreground input thread, not the top bar.
//! Read it on the existing clock tick, never during paint.
use super::{bar::scaled, canvas::Canvas, design::color};
use std::cell::RefCell;
use windows::core::HSTRING;
use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
    Globalization::{
        GetLocaleInfoW, LOCALE_SISO3166CTRYNAME, LOCALE_SISO639LANGNAME,
        LOCALE_SLOCALIZEDDISPLAYNAME,
    },
    Graphics::Gdi::{DT_CENTER, DT_SINGLELINE, DT_VCENTER},
    UI::{
        Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL},
        WindowsAndMessaging::*,
    },
};

#[derive(Default)]
struct Indicator {
    layouts: Vec<HKL>,
    labels: Vec<(String, String)>,
    current: Option<usize>,
}
thread_local! {
    static INDICATOR:RefCell<Indicator>=RefCell::new(Indicator::default());
}

fn layouts() -> Vec<HKL> {
    // SAFETY: HKLs are borrowed from Windows. The slice determines capacity
    // even if the user edits the list between the two calls.
    unsafe {
        let n = GetKeyboardLayoutList(None);
        if n <= 0 {
            return Vec::new();
        }
        let mut list = vec![HKL::default(); n as usize];
        let count = GetKeyboardLayoutList(Some(&mut list));
        list.truncate(count.max(0) as usize);
        list
    }
}

fn locale(h: HKL, kind: u32) -> String {
    let mut buf = [0; 160];
    // SAFETY: low word is the language ID, default sort. The API returns
    // the number of characters including the NUL, or zero on failure.
    let len = unsafe { GetLocaleInfoW(h.0 as u32 & 0xffff, kind, Some(&mut buf)) };
    String::from_utf16_lossy(&buf[..(len - 1).max(0) as usize])
}

fn labels(list: &[HKL]) -> Vec<(String, String)> {
    let languages: Vec<_> = list
        .iter()
        .map(|&h| locale(h, LOCALE_SISO639LANGNAME).to_uppercase())
        .collect();
    let mut names: Vec<_> = list
        .iter()
        .enumerate()
        .map(|(i, &h)| {
            let mut tag = languages[i].clone();
            if tag.is_empty() {
                tag = "KB".into();
            }
            if languages.iter().filter(|l| **l == languages[i]).count() > 1 {
                let region = locale(h, LOCALE_SISO3166CTRYNAME);
                if !region.is_empty() {
                    tag.push('-');
                    tag.push_str(&region);
                }
            }
            let name = locale(h, LOCALE_SLOCALIZEDDISPLAYNAME);
            (
                tag,
                if name.is_empty() {
                    "Keyboard layout".into()
                } else {
                    name
                },
            )
        })
        .collect();
    // Two physical keyboard variants may have the same locale.
    let original = names.clone();
    for (i, (tag, name)) in names.iter_mut().enumerate() {
        if original.iter().filter(|p| p.0 == original[i].0).count() > 1 {
            let index = original[..=i]
                .iter()
                .filter(|p| p.0 == original[i].0)
                .count();
            *tag = format!("{} {index}", languages[i]);
            *name = format!("{name} ({index})");
        }
    }
    names
}

#[derive(Clone, Copy)]
struct Target {
    root: HWND,
    thread: u32,
    focus: HWND,
}
impl Target {
    fn capture() -> Option<Self> {
        // SAFETY: query only, including the actual focused child control.
        unsafe {
            let root = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(root, None);
            if thread == 0 {
                return None;
            }
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let focus =
                if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndFocus.is_invalid() {
                    info.hwndFocus
                } else {
                    root
                };
            Some(Self {
                root,
                thread,
                focus,
            })
        }
    }

    fn current(self) -> HKL {
        // SAFETY: a stale thread returns no layout.
        unsafe { GetKeyboardLayout(self.thread) }
    }

    fn select(self, layout: HKL) {
        // SAFETY: only ask the same live input thread to change, using a
        // still-loaded HKL. DefWindowProc or the app handles the request.
        unsafe {
            if GetForegroundWindow() != self.root
                || GetWindowThreadProcessId(self.root, None) != self.thread
                || !layouts().contains(&layout)
            {
                return;
            }
            let target = if GetWindowThreadProcessId(self.focus, None) == self.thread {
                self.focus
            } else {
                self.root
            };
            if PostMessageW(
                target,
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(layout.0 as isize),
            )
            .is_ok()
            {
                // Check the actual result promptly. The app can decline.
                if let Some(bar) = super::state::primary_bar_hwnd() {
                    SetTimer(bar, REFRESH, 80, None);
                }
            }
        }
    }
}

pub(super) const REFRESH: usize = 0x4c59;

pub(super) fn refresh() {
    let list = layouts();
    let current = Target::capture().map(Target::current);
    let changed = INDICATOR.with(|s| s.borrow().layouts != list);
    let names = changed.then(|| labels(&list));
    INDICATOR.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(labels) = names {
            s.layouts = list;
            s.labels = labels;
        }
        s.current = current.and_then(|id| s.layouts.iter().position(|&h| h == id));
    });
}

fn next(index: usize, count: usize, backward: bool) -> Option<usize> {
    if count < 2 || index >= count {
        return None;
    }
    Some(if backward {
        (index + count - 1) % count
    } else {
        (index + 1) % count
    })
}

pub(super) fn cycle(backward: bool) {
    let Some(target) = Target::capture() else {
        return;
    };
    let list = layouts();
    let current = target.current();
    if let Some(index) = list
        .iter()
        .position(|&h| h == current)
        .and_then(|i| next(i, list.len(), backward))
    {
        target.select(list[index]);
    }
}

pub(super) fn bounds(anchor: RECT, dpi: u32, bar_h: i32) -> Option<RECT> {
    INDICATOR.with(|s| {
        let s = s.borrow();
        if s.layouts.len() < 2 {
            return None;
        }
        let width = if s.labels.iter().any(|(tag, _)| tag.len() > 3) {
            54
        } else {
            36
        };
        let right = anchor.left - scaled(3, dpi);
        Some(RECT {
            left: right - scaled(width, dpi),
            right,
            top: 0,
            bottom: bar_h,
        })
    })
}

pub(super) fn tip() -> String {
    INDICATOR.with(|s| {
        let s = s.borrow();
        let name = s
            .current
            .map(|i| s.labels[i].1.as_str())
            .unwrap_or("Keyboard layout");
        format!("{name}\nSwitch keyboard layout (Windows + Space)")
    })
}

pub(super) fn paint(c: &mut impl Canvas, rect: RECT) {
    let tag = INDICATOR.with(|s| {
        let s = s.borrow();
        s.current
            .map(|i| s.labels[i].0.clone())
            .unwrap_or_else(|| "KB".into())
    });
    c.set_font_size(scaled(12, 96));
    c.set_text_color(COLORREF(color::text()));
    c.text(rect, &tag, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
}

pub(super) fn menu(owner: HWND, rect: RECT) {
    let Some(target) = Target::capture() else {
        return;
    };
    let list = layouts();
    let names = labels(&list);
    let current = target.current();
    if list.len() < 2 {
        return;
    }
    // SAFETY: strings are copied by Windows. No state borrow crosses the
    // modal menu. Never restore focus over a newer user choice.
    unsafe {
        let mut bar = RECT::default();
        if GetWindowRect(owner, &mut bar).is_err() {
            return;
        }
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, (_, name)) in names.iter().enumerate() {
            let flags = if list[i] == current {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, i + 1, &HSTRING::from(name.replace('&', "&&")));
        }
        let _ = SetForegroundWindow(owner);
        let id = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTALIGN | TPM_TOPALIGN,
            bar.left + rect.right,
            bar.bottom,
            0,
            owner,
            None,
        );
        let _ = DestroyMenu(menu);
        if GetForegroundWindow() == owner
            && GetWindowThreadProcessId(target.root, None) == target.thread
        {
            let _ = SetForegroundWindow(target.root);
        }
        if let Some(&layout) = list.get((id.0 as usize).wrapping_sub(1)) {
            target.select(layout);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cycling_wraps_both_directions_and_ignores_stale_indices() {
        assert_eq!(next(0, 3, true), Some(2));
        assert_eq!(next(2, 3, false), Some(0));
        assert_eq!(next(1, 3, true), Some(0));
        assert_eq!(next(0, 1, false), None);
        assert_eq!(next(1, 0, true), None);
        assert_eq!(next(3, 3, false), None);
    }
    #[test]
    fn layout_precedes_the_arrow_and_leaves_space_for_promoted_icons() {
        use crate::imp::bar::{language_rect, qs_pill_layout, tray_chevron_rect, tray_icon_rect};
        let list = [0x0409, 0x0407, 0x0c07].map(|n| HKL(n as _)).to_vec();
        INDICATOR.with(|s| {
            s.replace(Indicator {
                labels: labels(&list),
                layouts: list,
                current: Some(1),
            })
        });
        for dpi in [96, 120, 144, 192, 240] {
            let h = scaled(24, dpi);
            let (pill, _) = qs_pill_layout(1920, dpi, h);
            let slot = language_rect(pill, dpi, h, true).unwrap();
            let tray = tray_chevron_rect(pill, dpi, h);
            let icon = tray_icon_rect(tray, dpi, 0);
            assert!(icon.right < slot.left && slot.right < tray.left && tray.right < pill.left);
            let secondary = language_rect(pill, dpi, h, false).unwrap();
            assert_eq!(secondary.right, pill.left - scaled(3, dpi));
            assert!(slot.right - slot.left >= scaled(50, dpi));
        }
        INDICATOR.with(|s| s.take());
        assert!(bounds(RECT::default(), 96, 24).is_none());
    }
    #[test]
    fn similar_locales_have_distinct_tags() {
        let ids = [0x0409, 0x0407, 0x0c07, 0x10409].map(|n| HKL(n as _));
        let names = labels(&ids);
        assert_eq!(names[1].0, "DE-DE");
        assert_eq!(names[2].0, "DE-AT");
        assert_ne!(names[0].0, names[3].0);
    }
    #[test]
    #[ignore = "read-only check of live Windows input layouts"]
    fn installed_layouts() {
        refresh();
        INDICATOR.with(|s| {
            let s = s.borrow();
            eprintln!("labels={:?}, active={:?}", s.labels, s.current);
            assert!(!s.layouts.is_empty());
        });
    }
}
