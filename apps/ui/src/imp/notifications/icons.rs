//! One lookup per sender per open calendar. Dropping the feed disconnects
//! the queues so a late reply cannot paint into a new calendar.
use super::{scaled, Canvas, RECT};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use windows::ApplicationModel::AppDisplayInfo;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

type Bitmap = (Vec<u8>, u32, u32);
type Request = (String, Option<AppDisplayInfo>);

struct Worker {
    requests: Sender<Request>,
    replies: Receiver<(String, Option<Bitmap>)>,
}

fn logo(info: AppDisplayInfo) -> Option<Bitmap> {
    let source = info
        .GetLogo(windows::Foundation::Size {
            Width: 48.,
            Height: 48.,
        })
        .ok()?;
    let stream = source.OpenReadAsync().ok()?.get().ok()?;
    crate::imp::image::square(&stream, 48)
}

fn visible((pixels, _, _): &Bitmap) -> bool {
    pixels.chunks_exact(4).any(|p| p[3] != 0)
}

fn start() -> Option<Worker> {
    let (requests, jobs) = mpsc::channel::<Request>();
    let (tx, replies) = mpsc::channel();
    std::thread::Builder::new()
        .name("sender-icons".into())
        .spawn(move || {
            // SAFETY: this worker owns its COM apartment and drops each WinRT
            // display object before uninitializing it.
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            for (id, info) in jobs {
                let pixels = info
                    .and_then(logo)
                    .filter(visible)
                    .or_else(|| crate::imp::app_icons::sender_pixels(&id).filter(visible));
                if tx.send((id, pixels)).is_err() {
                    break;
                }
            }
            unsafe { CoUninitialize() };
        })
        .ok()?;
    Some(Worker { requests, replies })
}

#[derive(Default)]
pub(super) struct Cache {
    worker: Option<Worker>,
    pending: usize,
    entries: HashMap<String, Option<Bitmap>>,
}

impl Cache {
    pub(super) fn request(
        &mut self,
        id: &str,
        info: impl FnOnce() -> windows::core::Result<AppDisplayInfo>,
    ) {
        if id.is_empty() || self.entries.contains_key(id) {
            return;
        }
        self.entries.insert(id.to_owned(), None);
        if self.worker.is_none() {
            self.worker = start();
        }
        if let Some(worker) = &self.worker {
            if worker.requests.send((id.to_owned(), info().ok())).is_ok() {
                self.pending += 1;
            }
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.pending != 0
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        let mut changed = false;
        while self.pending > 0 {
            match worker.replies.try_recv() {
                Ok((id, bitmap)) => {
                    self.pending -= 1;
                    changed |= bitmap.is_some();
                    self.entries.insert(id, bitmap);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(_) => {
                    self.pending = 0;
                    break;
                }
            }
        }
        changed
    }

    pub(super) fn paint(&self, c: &mut dyn Canvas, rect: RECT, id: &str) {
        if let Some(Some((pixels, w, h))) = self.entries.get(id) {
            c.bitmap_bgra(rect, 0, pixels, *w, *h);
        } else {
            c.glyph(rect, "\u{EA8F}"); // Fluent Ringer
        }
    }
}

pub(super) fn bounds(row: RECT, dpi: u32) -> RECT {
    let side = scaled(16, dpi);
    let left = row.left + scaled(6, dpi);
    let top = row.top + ((row.bottom - row.top) / 2 - side) / 2;
    RECT {
        left,
        top,
        right: left + side,
        bottom: top + side,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "read-only check of installed Windows icons without accessing notifications"]
    fn installed_sender_icons() {
        use windows::{core::HSTRING, ApplicationModel::AppInfo};
        // SAFETY: this test owns its COM apartment, and only looks up
        // fixed application IDs. No Windows notification access needed.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        }
        let mut loaded = 0;
        for id in [
            "Microsoft.Windows.Explorer",
            "Chrome",
            "MSEdge",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
        ] {
            let info = AppInfo::GetFromAppUserModelId(&HSTRING::from(id))
                .and_then(|a| a.DisplayInfo())
                .ok();
            let worker = start().unwrap();
            worker.requests.send((id.to_owned(), info)).unwrap();
            let (_, image) = worker
                .replies
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            eprintln!("{id}: icon available = {}", image.is_some());
            if let Some((bytes, w, h)) = image {
                assert_eq!(bytes.len(), (w * h * 4) as usize);
                loaded += 1;
            }
        }
        unsafe {
            CoUninitialize();
        }
        assert!(loaded > 0);
    }

    #[test]
    fn icon_stays_in_sender_line_at_each_scale() {
        for dpi in [96, 120, 144, 192, 240] {
            let row = RECT {
                left: 10,
                top: -17,
                right: 410,
                bottom: -17 + scaled(super::super::ROW_HEIGHT, dpi),
            };
            let icon = bounds(row, dpi);
            assert_eq!(icon.right - icon.left, scaled(16, dpi));
            assert!(icon.top >= row.top && icon.bottom <= row.top + (row.bottom - row.top) / 2);
        }
    }
    #[test]
    fn unavailable_or_transparent_icons_keep_the_bell() {
        assert!(!visible(&(vec![255, 255, 255, 0], 1, 1)));
        assert!(visible(&(vec![0, 0, 0, 255], 1, 1)));
        let mut cache = Cache::default();
        cache.entries.insert("missing".into(), None);
        for id in ["", "missing"] {
            cache.request(id, || panic!("redundant lookup"));
        }
        assert!(!cache.busy());
    }
}
