//! Search usage belongs to this UI thread. A single worker owns its file.
//! During loading, edits are applied immediately and replayed over the saved
//! data when it arrives. Clear is ordered with saves, including at startup.
use super::UsageHistory;
use std::{
    cell::RefCell,
    sync::{mpsc, Arc},
};

#[derive(Clone)]
enum Edit {
    Record(String, u64),
    Clear,
}
impl Edit {
    fn apply(&self, history: &mut UsageHistory) {
        match self {
            Edit::Record(id, now) => history.record(id, *now),
            Edit::Clear => history.clear(),
        }
    }
}

#[derive(Default)]
struct Cache {
    data: Arc<UsageHistory>,
    loading: Option<(mpsc::Receiver<UsageHistory>, Vec<Edit>)>,
    writer: Option<mpsc::Sender<Edit>>,
}
impl Cache {
    fn snapshot(&mut self) -> Arc<UsageHistory> {
        if let Some((rx, pending)) = &self.loading {
            match rx.try_recv() {
                Ok(mut data) => {
                    for edit in pending {
                        edit.apply(&mut data);
                    }
                    self.data = Arc::new(data);
                    self.loading = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.loading = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        self.data.clone()
    }
    fn edit(&mut self, edit: Edit) {
        self.snapshot();
        edit.apply(Arc::make_mut(&mut self.data));
        if let Some((_, pending)) = &mut self.loading {
            pending.push(edit.clone());
        }
        if let Some(writer) = &self.writer {
            let _ = writer.send(edit);
        }
    }
}
thread_local! {static CACHE:RefCell<Cache>=RefCell::new(Cache::default());}

pub(super) fn start(owner: isize) {
    let (writer, rx) = mpsc::channel::<Edit>();
    let (ready, loaded) = mpsc::channel();
    CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        c.loading = Some((loaded, Vec::new()));
        c.writer = Some(writer);
    });
    let _ = std::thread::Builder::new()
        .name("search-history".into())
        .spawn(move || {
            let Some(path) = super::usage_path() else {
                return;
            };
            let mut data = UsageHistory::load(&path);
            if ready.send(data.clone()).is_err() {
                return;
            }
            // SAFETY: this is the long-lived search notification window. No
            // pointers are passed, and posting to a destroyed owner can fail.
            unsafe {
                use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    HWND(owner as _),
                    super::apps::WM_SEARCH_APPS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            while let Ok(edit) = rx.recv() {
                edit.apply(&mut data);
                let result = match edit {
                    Edit::Clear => std::fs::remove_file(&path),
                    Edit::Record(..) => data.save(&path),
                };
                if let Err(e) = result {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(error=?e,"search history update failed");
                    }
                }
            }
        });
}
pub(super) fn snapshot() -> Arc<UsageHistory> {
    CACHE.with(|c| c.borrow_mut().snapshot())
}
pub(super) fn record(id: String) {
    CACHE.with(|c| c.borrow_mut().edit(Edit::Record(id, super::now_secs())))
}
pub(super) fn clear() {
    CACHE.with(|c| c.borrow_mut().edit(Edit::Clear))
}

#[test]
fn slow_load_respects_early_opens_and_clear() {
    let (tx, rx) = mpsc::channel();
    let mut cache = Cache {
        loading: Some((rx, Vec::new())),
        ..Default::default()
    };
    let mut old = UsageHistory::default();
    old.record("old", 1);
    cache.edit(Edit::Record("first".into(), 2));
    assert!(cache.snapshot().boost("first", 2) > 0.);
    cache.edit(Edit::Clear);
    cache.edit(Edit::Record("new".into(), 3));
    tx.send(old).unwrap();
    let data = cache.snapshot();
    assert_eq!(data.boost("old", 4), 0.);
    assert_eq!(data.boost("first", 4), 0.);
    assert!(data.boost("new", 4) > 0.);
}
