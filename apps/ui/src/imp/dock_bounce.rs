//! Desktop dock icons that bounce: while their app is starting, and when
//! one of its windows asks for attention.
//!
//! A launch bounces until the app's first window shows up, or for ten
//! seconds at most. An attention request bounces three times and then
//! leaves a glow behind the icon until the window is brought forward.
//! Bounces are keyed by the dock entry's identity (see
//! [`super::dock::bounce_key`]), so Super+N and the shell hook can start
//! them without holding the dock.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One hop, up and back down.
const PERIOD_MS: f32 = 600.0;
/// Longest a launch bounces before giving up on a window.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Hops an attention request makes before resting.
const ATTENTION_HOPS: f32 = 3.0;

/// How high an icon is `elapsed_ms` into its bouncing, for a hop of
/// `height`: up and down once per period, landing on the dock between
/// hops.
pub(crate) fn bounce_offset(elapsed_ms: f32, height: f32) -> f32 {
    let t = (elapsed_ms % PERIOD_MS) / PERIOD_MS;
    height * (std::f32::consts::PI * t).sin().max(0.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Launch,
    Attention,
}

struct Entry {
    key: String,
    started: Instant,
    kind: Kind,
}

/// The icons bouncing now.
pub(crate) struct Bounces {
    entries: Vec<Entry>,
    /// Reduced motion: nothing moves, though an attention glow still shows.
    reduced: bool,
}

impl Bounces {
    pub(crate) fn new(reduced: bool) -> Self {
        Self { entries: Vec::new(), reduced }
    }

    fn start(&mut self, key: String, now: Instant, kind: Kind) {
        self.entries.retain(|e| !(e.key == key && e.kind == kind));
        self.entries.push(Entry { key, started: now, kind });
    }

    pub(crate) fn start_launch(&mut self, key: String, now: Instant) {
        self.start(key, now, Kind::Launch);
    }

    pub(crate) fn start_attention(&mut self, key: String, now: Instant) {
        self.start(key, now, Kind::Attention);
    }

    /// The app's window has appeared: its launch bounce is over.
    pub(crate) fn stop_launch(&mut self, key: &str) {
        self.entries.retain(|e| !(e.key == key && e.kind == Kind::Launch));
    }

    /// The window asking for attention has been brought forward.
    pub(crate) fn stop_attention(&mut self, key: &str) {
        self.entries.retain(|e| !(e.key == key && e.kind == Kind::Attention));
    }

    /// Drops launches that never got a window.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|e| e.kind != Kind::Launch || now.duration_since(e.started) <= LAUNCH_TIMEOUT);
    }

    fn moving(&self, e: &Entry, now: Instant) -> bool {
        let elapsed = now.duration_since(e.started);
        !self.reduced
            && match e.kind {
                Kind::Launch => elapsed <= LAUNCH_TIMEOUT,
                Kind::Attention => elapsed.as_secs_f32() * 1000.0 < ATTENTION_HOPS * PERIOD_MS,
            }
    }

    /// How high `key`'s icon is, as a share of a full hop (0..1).
    pub(crate) fn offset(&self, key: &str, now: Instant) -> f32 {
        self.entries
            .iter()
            .filter(|e| e.key == key && self.moving(e, now))
            .map(|e| bounce_offset(now.duration_since(e.started).as_secs_f32() * 1000.0, 1.0))
            .fold(0.0, f32::max)
    }

    /// Whether any icon is in the air, which is whether the dock needs
    /// another frame.
    pub(crate) fn any_active(&self, now: Instant) -> bool {
        self.entries.iter().any(|e| self.moving(e, now))
    }

    /// Whether `key`'s icon has an attention request waiting.
    pub(crate) fn glowing(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key && e.kind == Kind::Attention)
    }
}

thread_local! {
    static BOUNCES: RefCell<Bounces> = RefCell::new(Bounces::new(false));
}

fn with<R>(f: impl FnOnce(&mut Bounces) -> R) -> R {
    let reduced = super::state::animation_config().1;
    BOUNCES.with(|b| {
        let mut b = b.borrow_mut();
        b.reduced = reduced;
        f(&mut b)
    })
}

/// Starts `key`'s launch bounce, if launch bounces are switched on.
pub(crate) fn start_launch(key: String) {
    if super::state::dock_features().launch_bounce {
        with(|b| b.start_launch(key, Instant::now()));
    }
}

pub(crate) fn stop_launch(key: &str) {
    with(|b| b.stop_launch(key));
}

pub(crate) fn offset(key: &str) -> f32 {
    with(|b| {
        let now = Instant::now();
        b.prune(now);
        b.offset(key, now)
    })
}

pub(crate) fn any_active() -> bool {
    with(|b| b.any_active(Instant::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    #[test]
    fn bounce_starts_and_lands_on_the_dock() {
        assert!(bounce_offset(0.0, 10.0).abs() < 1e-4);
        assert!((bounce_offset(300.0, 10.0) - 10.0).abs() < 1e-4);
        assert!(bounce_offset(600.0, 10.0).abs() < 1e-4);
        assert!(bounce_offset(150.0, 10.0) > 0.0);
    }

    #[test]
    fn launch_bounce_expires_after_ten_seconds() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_launch("a".into(), t);
        assert!(b.any_active(at(t, 9_000)));
        assert!(b.offset("a", at(t, 9_300)) > 0.0);
        b.prune(at(t, 10_001));
        assert!(!b.any_active(at(t, 10_001)));
        assert_eq!(b.offset("a", at(t, 10_300)), 0.0);
    }

    #[test]
    fn attention_bounces_three_times_then_rests() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_attention("a".into(), t);
        assert!(b.offset("a", at(t, 1_500)) > 0.0);
        assert!(b.any_active(at(t, 1_700)));
        assert_eq!(b.offset("a", at(t, 2_100)), 0.0);
        assert!(!b.any_active(at(t, 2_100)));
        assert!(b.glowing("a"), "the glow stays until the window is seen");
    }

    #[test]
    fn reduced_motion_offset_is_zero() {
        let t = Instant::now();
        let mut b = Bounces::new(true);
        b.start_launch("a".into(), t);
        assert_eq!(b.offset("a", at(t, 300)), 0.0);
        assert!(!b.any_active(at(t, 300)));
    }

    #[test]
    fn stopping_a_launch_leaves_attention_alone() {
        let t = Instant::now();
        let mut b = Bounces::new(false);
        b.start_launch("a".into(), t);
        b.start_attention("b".into(), t);
        b.stop_launch("a");
        assert_eq!(b.offset("a", at(t, 300)), 0.0);
        assert!(b.offset("b", at(t, 300)) > 0.0);
    }
}
