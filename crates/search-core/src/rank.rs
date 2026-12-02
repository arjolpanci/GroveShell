//! Scoring results, and remembering what was opened.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::query::MatchKind;

/// What a result is.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    App,
    Setting,
    File,
    Folder,
    Window,
    Command,
}

/// Points per step of match quality. Kind priority, usage and location
/// all stay inside one step, so they reorder results of equal quality
/// (usage may lift a result by one step) but never turn a poor match
/// into a strong one.
const STEP: f32 = 10.0;
/// The most usage can add: a little over one step.
const USAGE_MAX: f32 = 12.0;
/// The most a location can take away: under one step.
const PENALTY_MAX: f32 = 8.0;

/// A result's score; higher ranks first.
pub fn score(kind: Kind, quality: MatchKind, usage: f32, location_penalty: f32) -> f32 {
    let quality = match quality {
        MatchKind::Substring => 1.0,
        MatchKind::WordStart => 2.0,
        MatchKind::Prefix => 3.0,
        MatchKind::Whole => 4.0,
    } * STEP;
    use Kind::*;
    let kind = match kind {
        App => 0.6,
        Setting => 0.5,
        Window => 0.4,
        Command => 0.3,
        Folder => 0.2,
        File => 0.1,
    };
    let usage = USAGE_MAX * (1.0 - (-usage.max(0.0)).exp());
    quality + kind + usage - location_penalty.clamp(0.0, PENALTY_MAX)
}

/// How much a file's location should push it down: system and program
/// folders, hidden or system files, and very deep paths.
pub fn location_penalty(path_lower: &str, hidden_or_system: bool) -> f32 {
    let mut penalty = 0.0;
    if [r"\windows\", r"\program files", r"\programdata\", r"\appdata\"].iter().any(|p| path_lower.contains(p)) {
        penalty += 4.0;
    }
    if hidden_or_system {
        penalty += 2.5;
    }
    let depth = path_lower.matches('\\').count();
    penalty += (depth.saturating_sub(6) as f32 * 0.25).min(1.5);
    penalty.min(PENALTY_MAX)
}

/// Half-life of a remembered open.
const HALF_LIFE_SECS: f64 = 14.0 * 86_400.0;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Use {
    count: u32,
    last: u64,
}

/// What has been opened, how often and how recently. Only ids of opened
/// items are kept, never what was typed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageHistory {
    items: HashMap<String, Use>,
}

impl UsageHistory {
    /// Loads the history, or an empty one if the file is missing or
    /// unreadable.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(tmp, path)
    }

    pub fn record(&mut self, id: &str, now_secs: u64) {
        let entry = self.items.entry(id.to_string()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last = entry.last.max(now_secs);
    }

    /// The usage term for [`score`]: 0 for something never opened, more
    /// for something opened often, fading with time since the last open.
    pub fn boost(&self, id: &str, now_secs: u64) -> f32 {
        let Some(u) = self.items.get(id) else { return 0.0 };
        let age = now_secs.saturating_sub(u.last) as f64;
        ((u.count as f64).ln_1p() * 0.5f64.powf(age / HALF_LIFE_SECS)) as f32
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::MatchKind;

    #[test]
    fn quality_orders_within_a_kind() {
        let s = |q| score(Kind::File, q, 0.0, 0.0);
        assert!(s(MatchKind::Whole) > s(MatchKind::Prefix));
        assert!(s(MatchKind::Prefix) > s(MatchKind::WordStart));
        assert!(s(MatchKind::WordStart) > s(MatchKind::Substring));
    }

    #[test]
    fn kind_priority_breaks_ties() {
        let s = |k| score(k, MatchKind::Prefix, 0.0, 0.0);
        assert!(s(Kind::App) > s(Kind::Setting));
        assert!(s(Kind::Setting) > s(Kind::Window));
        assert!(s(Kind::Window) > s(Kind::Command));
        assert!(s(Kind::Command) > s(Kind::Folder));
        assert!(s(Kind::Folder) > s(Kind::File));
    }

    #[test]
    fn system_locations_rank_lower() {
        assert!(location_penalty(r"c:\windows\system32\report.dll", false) > location_penalty(r"d:\work\report.docx", false));
        assert!(location_penalty(r"d:\work\x", true) > 0.0);
        let windows = score(Kind::File, MatchKind::Prefix, 0.0, location_penalty(r"c:\windows\report.dll", false));
        assert!(score(Kind::File, MatchKind::Prefix, 0.0, 0.0) > windows);
    }

    #[test]
    fn a_penalty_never_drops_a_result_a_whole_step() {
        let worst = location_penalty(r"c:\windows\a\b\c\d\e\f\g\h\i\j\k\appdata\x", true);
        assert!(score(Kind::File, MatchKind::Prefix, 0.0, worst) > score(Kind::File, MatchKind::WordStart, 0.0, 0.0) - 10.0);
        assert!(score(Kind::File, MatchKind::Whole, 0.0, worst) > score(Kind::File, MatchKind::Substring, 0.0, 0.0));
    }

    #[test]
    fn usage_lifts_one_step_but_not_across_the_scale() {
        let used = score(Kind::File, MatchKind::WordStart, 10.0, 0.0);
        assert!(used > score(Kind::File, MatchKind::Prefix, 0.0, 0.0));
        assert!(score(Kind::File, MatchKind::Substring, 10.0, 0.0) < score(Kind::File, MatchKind::Whole, 0.0, 0.0));
    }

    #[test]
    fn usage_decays_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.json");
        let mut u = UsageHistory::default();
        u.record("a", 0);
        u.save(&p).unwrap();
        let u = UsageHistory::load(&p);
        assert!(u.boost("a", 0) > 0.0);
        assert!(u.boost("a", 0) > u.boost("a", 30 * 86_400));
        assert_eq!(u.boost("b", 0), 0.0);
    }

    #[test]
    fn more_opens_mean_a_bigger_boost() {
        let mut u = UsageHistory::default();
        u.record("a", 0);
        u.record("b", 0);
        u.record("b", 0);
        assert!(u.boost("b", 0) > u.boost("a", 0));
    }

    #[test]
    fn corrupt_usage_file_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.json");
        std::fs::write(&p, "{nope").unwrap();
        assert_eq!(UsageHistory::load(&p).boost("a", 0), 0.0);
        assert_eq!(UsageHistory::load(&dir.path().join("missing.json")).boost("a", 0), 0.0);
    }

    #[test]
    fn clear_forgets_everything() {
        let mut u = UsageHistory::default();
        u.record("a", 0);
        u.clear();
        assert_eq!(u.boost("a", 0), 0.0);
    }
}
