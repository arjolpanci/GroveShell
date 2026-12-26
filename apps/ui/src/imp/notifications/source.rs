//! Only the worker touches WinRT history and the Windows banner journal.
//! The UI receives copies, never a WinRT object or a cross-thread pointer.
use super::{item, Access, AsyncStatus, Item, Listener, NotificationKinds};
use groveshell_common::notification_banners::Session;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{E_INVALIDARG, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::UI::Notifications::{ToastNotificationManager, ToastNotificationMode};

pub(super) static FAILED: AtomicBool = AtomicBool::new(false);
pub(super) static GRANTED: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
pub(super) struct Update {
    pub live: HashSet<u32>,
    pub fresh: Vec<Item>,
    pub revised: Vec<Item>,
}

// Only reread the text of banners still in the UI queue. Never hold the
// lock across a WinRT call or a message to the window thread.
static WATCHED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

pub(super) fn watch(ids: impl Iterator<Item = u32>) {
    let next = ids.collect();
    *WATCHED.lock().unwrap() = next;
}

fn content_id(row: &Item) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    (&row.app, &row.summary).hash(&mut hash);
    hash.finish()
}

pub(crate) struct Worker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A disconnect remains observable even if shutdown interrupts
        // an in-flight WinRT operation before the outer wait.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn start(hwnd: HWND, tx: SyncSender<Update>) -> Option<Worker> {
    let (stop, rx) = mpsc::channel();
    let target = hwnd.0 as isize;
    let thread = std::thread::Builder::new()
        .name("clock-banners".into())
        .spawn(move || {
            // Repair a previous hard exit even when access has since been denied.
            groveshell_common::notification_banners::restore();
            // SAFETY: this new thread owns the apartment. All WinRT values
            // and borrowed settings drop before the matching uninitialize.
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok() {
                run(HWND(target as _), tx, rx);
                unsafe { CoUninitialize() };
            }
        })
        .ok()?;
    Some(Worker {
        stop: Some(stop),
        thread: Some(thread),
    })
}

fn stopped(rx: &Receiver<()>, wait: Duration) -> bool {
    !matches!(rx.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Timeout))
}

fn snapshot(rx: &Receiver<()>, seen: &HashSet<u32>) -> Option<(Vec<Item>, HashSet<u32>)> {
    let listener = Listener::Current().ok()?;
    let allowed = match listener.GetAccessStatus() {
        Ok(access) => access == Access::Allowed,
        Err(e) if e.code() == E_INVALIDARG => GRANTED.load(Ordering::Acquire),
        _ => false,
    };
    if !allowed {
        return None;
    }
    let op = listener
        .GetNotificationsAsync(NotificationKinds::Toast)
        .ok()?;
    let start = Instant::now();
    while op.Status().ok()? == AsyncStatus::Started {
        if start.elapsed() >= Duration::from_secs(3) || stopped(rx, Duration::from_millis(40)) {
            let _ = op.Cancel();
            return None;
        }
    }
    let list = op.GetResults().ok()?;
    let mut items = Vec::new();
    let mut present = HashSet::new();
    let watched: HashSet<_> = WATCHED.lock().unwrap().iter().copied().collect();
    for index in 0..list.Size().ok()? {
        let n = list.GetAt(index).ok()?;
        let id = n.Id().ok()?;
        present.insert(id);
        if seen.contains(&id) && !watched.contains(&id) {
            continue;
        }
        if let Ok(row) = item(n) {
            if !row.app_id.is_empty() && !row.summary.is_empty() {
                items.push(row);
            }
        }
    }
    Some((items, present))
}

fn windows_time() -> i64 {
    // WinRT DateTime counts 100 ns units since 1601.
    116_444_736_000_000_000
        + (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            / 100) as i64
}

#[derive(Default)]
struct History {
    seen: HashSet<u32>,
    // A sender is eligible only for events created AFTER confirmed takeover.
    since: HashMap<String, i64>,
    // Only IDs of senders with readable history, never message contents.
    // None means the next successful snapshot may try immediately.
    senders: HashMap<String, Option<Instant>>,
    // A content fingerprint detects edits without retaining message text.
    displayed: HashMap<u32, (String, u64)>,
}

impl History {
    fn release(&mut self) {
        self.since.clear();
        self.displayed.clear();
        self.seen.clear();
        for retry in self.senders.values_mut() {
            *retry = None;
        }
    }

    fn claim_senders(&mut self, items: &[Item], now: Instant, mut claim: impl FnMut(&str) -> bool) {
        for row in items {
            self.senders.entry(row.app_id.clone()).or_default();
        }
        for (id, retry) in &mut self.senders {
            // Never override a later Windows Settings change during a lease.
            if self.since.contains_key(id) || retry.is_some_and(|at| at > now) {
                continue;
            }
            if claim(id) {
                self.since.insert(id.clone(), windows_time());
            } else {
                // Windows can publish a toast before creating its sender key.
                *retry = Some(now + Duration::from_secs(5));
            }
        }
    }

    fn collect(&mut self, items: Vec<Item>, allowed: bool, owns: impl Fn(&str) -> bool) -> Update {
        let mut update = Update::default();
        let mut verified = HashMap::new();
        for row in items {
            let first = self.seen.insert(row.id);
            if !allowed
                || !self.since.get(&row.app_id).is_some_and(|&t| row.time > t)
                || !*verified
                    .entry(row.app_id.clone())
                    .or_insert_with(|| owns(&row.app_id))
            {
                continue;
            }
            if first {
                self.displayed.insert(row.id, (row.app_id.clone(), content_id(&row)));
                update.fresh.push(row);
            } else if let Some((sender, previous)) = self.displayed.get_mut(&row.id) {
                let next = content_id(&row);
                if *sender == row.app_id && *previous != next {
                    *previous = next;
                    update.revised.push(row);
                }
            }
        }
        self.displayed
            .retain(|_, (app, _)| allowed && *verified.entry(app.clone()).or_insert_with(|| owns(app)));
        update.live.extend(self.displayed.keys().copied());
        update.fresh.sort_by_key(|row| row.time);
        update
    }
}

fn run(hwnd: HWND, tx: SyncSender<Update>, rx: Receiver<()>) {
    let mut session = None;
    let mut history = History::default();
    let mut live = HashSet::new();
    while !FAILED.load(Ordering::Acquire) {
        let mode = ToastNotificationManager::GetDefault()
            .and_then(|m| m.NotificationMode())
            .ok();
        // Return control to Windows for its own priority/alarms exceptions.
        // SAFETY: plain shell query with no pointer arguments.
        let available =
            unsafe { SHQueryUserNotificationState() }.ok() == Some(QUNS_ACCEPTS_NOTIFICATIONS);
        let update = if let Some((items, present)) = mode
            .filter(|m| available && *m == ToastNotificationMode::Unrestricted)
            .and_then(|_| snapshot(&rx, &history.seen))
        {
            if FAILED.load(Ordering::Acquire) || stopped(&rx, Duration::ZERO) {
                break;
            }
            history.seen.retain(|id| present.contains(id));
            history.displayed.retain(|id, _| present.contains(id));
            if session.is_none() {
                session = Session::begin();
            }
            let Some(lease) = session.as_mut() else {
                if stopped(&rx, Duration::from_secs(4)) {
                    break;
                }
                continue;
            };
            // Only take over senders with a readable entry. This batch
            // was already delivered by Windows, including any new sender.
            history.claim_senders(&items, Instant::now(), |id| lease.claim(id));
            history.collect(items, available, |id| lease.owns(id))
        } else {
            // Access revoked, listener failed or Windows mode unavailable.
            // Dropping the lease restores banners before another attempt.
            session = None;
            history.release();
            Update::default()
        };
        if !update.fresh.is_empty() || !update.revised.is_empty() || update.live != live {
            live.clone_from(&update.live);
            if tx.try_send(update).is_err() {
                break;
            }
            // SAFETY: no payload pointers, a destroyed window fails closed.
            if unsafe { PostMessageW(hwnd, super::banners::UPDATE, WPARAM(0), LPARAM(0)) }.is_err()
            {
                break;
            }
        }
        if stopped(&rx, Duration::from_secs(1)) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: u32, time: i64) -> Item {
        Item {
            id,
            time,
            app_id: "sender".into(),
            app: "App".into(),
            summary: "Hello".into(),
        }
    }

    #[test]
    #[ignore = "read-only check of Windows listener access, without reading notifications"]
    fn check_windows_notification_access() {
        // SAFETY: this test thread owns its apartment. No prompt or access request.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        }
        let access = Listener::Current().and_then(|l| l.GetAccessStatus());
        let mode = ToastNotificationManager::GetDefault().and_then(|m| m.NotificationMode());
        // SAFETY: plain status query followed by balanced apartment teardown.
        let available = unsafe { SHQueryUserNotificationState() };
        unsafe { CoUninitialize() };
        eprintln!("access={access:?}, mode={mode:?}, state={available:?}");
    }

    #[test]
    fn delayed_sender_registration_retries_without_needing_another_notification() {
        let mut h = History::default();
        let now = Instant::now();
        h.claim_senders(&[row(1, 1)], now, |_| false);
        h.claim_senders(&[], now, |_| panic!("retry too early"));
        h.claim_senders(&[], now + Duration::from_secs(5), |_| true);
        let since = h.since["sender"];
        assert_eq!(h.collect(vec![row(2, since + 1)], true, |_| true).fresh.len(), 1);
        h.claim_senders(&[], now + Duration::from_secs(20), |_| panic!("already claimed"));
    }

    #[test]
    fn resume_reclaims_a_sender_even_if_the_app_cleared_its_history() {
        let mut h = History::default();
        h.claim_senders(&[row(1, 1)], Instant::now(), |_| true);
        h.release();
        assert!(h.since.is_empty());
        h.claim_senders(&[], Instant::now(), |_| true);
        let since = h.since["sender"];
        let update = h.collect(vec![row(1, since), row(2, since + 1)], true, |_| true);
        assert_eq!(update.fresh.len(), 1);
        assert_eq!(update.fresh[0].id, 2);
    }

    #[test]
    fn stop_interrupts_both_the_listener_and_outer_wait() {
        let (stop, rx) = mpsc::channel();
        drop(stop);
        assert!(stopped(&rx, Duration::ZERO));
        assert!(stopped(&rx, Duration::ZERO));
    }

    #[test]
    fn history_native_delivery_and_repeated_snapshots_are_never_replayed() {
        let mut h = History::default();
        assert!(h.collect(vec![row(1, 1)], true, |_| true).fresh.is_empty());
        h.since.insert("sender".into(), 5);
        let update = h.collect(
            vec![row(1, 1), row(2, 5), row(3, 6), row(3, 6)],
            true,
            |_| true,
        );
        assert_eq!(update.fresh.len(), 1);
        assert_eq!(update.fresh[0].id, 3);
        assert!(h.collect(vec![row(3, 7)], true, |_| true).fresh.is_empty());
        assert!(h.collect(vec![], true, |_| true).live.contains(&3));
        assert!(h.collect(vec![], true, |_| false).live.is_empty());
    }

    #[test]
    fn edited_text_is_sent_once_without_a_new_banner() {
        let mut h = History::default();
        h.since.insert("sender".into(), 1);
        h.collect(vec![row(1, 2)], true, |_| true);
        let mut changed = row(1, 2);
        changed.summary = "Done".into();
        let update = h.collect(vec![changed.clone()], true, |_| true);
        assert!(update.fresh.is_empty());
        assert_eq!(update.revised[0].summary, "Done");
        assert!(h.collect(vec![changed], true, |_| true).revised.is_empty());
        assert!(h.collect(vec![row(1, 2)], true, |_| false).revised.is_empty());
    }

    #[test]
    fn quiet_hours_and_lost_ownership_do_not_queue_a_second_banner() {
        let mut h = History::default();
        h.since.insert("sender".into(), 1);
        assert!(h.collect(vec![row(2, 2)], false, |_| true).fresh.is_empty());
        assert!(h.collect(vec![row(3, 3)], true, |_| false).fresh.is_empty());
        assert!(h
            .collect(vec![row(2, 2), row(3, 3)], true, |_| true)
            .fresh
            .is_empty());
    }
}
