//! Session commands search can run: lock, sign out, sleep, restart, shut down.

use groveshell_search_core::query::{MatchKind, Query};
use groveshell_search_core::rank::{score, Kind, UsageHistory};

use super::super::session_menu::SessionAction;
use super::{match_title, usage_id, Hit, Target};

const COMMANDS: &[(&str, &[&str], SessionAction)] = &[
    ("Lock", &["lock screen", "lock pc"], SessionAction::Lock),
    ("Sign out", &["log off", "log out", "logout", "sign off"], SessionAction::SignOut),
    ("Sleep", &["suspend", "standby"], SessionAction::Sleep),
    ("Restart", &["reboot", "restart pc"], SessionAction::Restart),
    ("Shut down", &["shutdown", "power off", "turn off"], SessionAction::ShutDown),
];

pub(crate) fn command_hits(query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    let mut hits: Vec<Hit> = COMMANDS
        .iter()
        .filter_map(|&(name, keywords, action)| {
            let quality = match_title(name, query).or_else(|| {
                keywords.iter().filter_map(|k| match_title(k, query)).max().map(|m| m.min(MatchKind::WordStart))
            })?;
            let target = Target::Command(action);
            let boost = usage_id(&target).map(|id| usage.boost(&id, now)).unwrap_or(0.0);
            Some(Hit {
                kind: Kind::Command,
                title: name.to_string(),
                subtitle: "Session".to_string(),
                score: score(Kind::Command, quality, boost, 0.0),
                target,
                icon_key: None,
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::query::Query;
    use groveshell_search_core::rank::UsageHistory;

    #[test]
    fn reboot_finds_restart() {
        assert_eq!(command_hits(&Query::parse("reboot"), &UsageHistory::default(), 0)[0].title, "Restart");
    }

    #[test]
    fn shut_finds_shut_down() {
        let hits = command_hits(&Query::parse("shut"), &UsageHistory::default(), 0);
        assert_eq!(hits[0].title, "Shut down");
    }

    #[test]
    fn unrelated_words_find_nothing() {
        assert!(command_hits(&Query::parse("firefox"), &UsageHistory::default(), 0).is_empty());
    }
}
