//! Recovery: the settings GroveShell changes while it runs, whether any
//! were left behind, and buttons to put them back, one at a time or all.
//!
//! The checks and restores live in `groveshell_common::recovery`, shared
//! with `groveshell-cli doctor`. Restoring can restart Explorer, which
//! takes seconds, so it runs on a worker thread and the page repaints
//! when it is done.

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use groveshell_common::recovery::{self, Finding, Item, Verdict, ITEMS};
use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Row, Severity};

use super::Page;

const ROW_SUMMARY: u32 = 1;
const ROW_RESTORE_ALL: u32 = 2;
const ROW_RESTART_EXPLORER: u32 = 3;
const ROW_ITEM_BASE: u32 = 10;

/// How long a reading stays good: `cards()` runs on every paint and
/// mouse move, and a reading walks every top-level window.
const MAX_AGE: Duration = Duration::from_secs(2);

thread_local! {
    static READING: RefCell<Option<(Instant, bool, Vec<Finding>)>> = const { RefCell::new(None) };
}

/// What the last restore did, or that one is running. Written by the
/// worker thread, so not thread-local.
static LAST: Mutex<Option<Outcome>> = Mutex::new(None);

#[derive(Clone)]
enum Outcome {
    Working(&'static str),
    Done(Vec<(Item, Result<String, String>)>),
}

fn reading() -> (bool, Vec<Finding>) {
    let fresh = READING.with(|r| {
        r.borrow().as_ref().filter(|(at, _, _)| at.elapsed() < MAX_AGE).map(|(_, running, f)| (*running, f.clone()))
    });
    fresh.unwrap_or_else(|| {
        let running = recovery::shell_running();
        let findings = recovery::inspect();
        READING.with(|r| *r.borrow_mut() = Some((Instant::now(), running, findings.clone())));
        (running, findings)
    })
}

fn outcome() -> Option<Outcome> {
    LAST.lock().ok().and_then(|l| l.clone())
}

fn busy() -> bool {
    matches!(outcome(), Some(Outcome::Working(_)))
}

/// Runs `work` on a worker thread, showing `label` meanwhile, then
/// repaints with what it reported.
fn run(label: &'static str, work: impl FnOnce() -> Vec<(Item, Result<String, String>)> + Send + 'static) {
    if busy() {
        return;
    }
    if let Ok(mut l) = LAST.lock() {
        *l = Some(Outcome::Working(label));
    }
    std::thread::spawn(move || {
        let results = work();
        if let Ok(mut l) = LAST.lock() {
            *l = Some(Outcome::Done(results));
        }
        crate::imp::tray::post_repaint();
    });
}

fn item_glyph(item: Item) -> &'static str {
    match item {
        Item::Explorer => glyph::FOLDER,
        Item::TaskbarVisible | Item::TaskbarAutoHide | Item::WorkAreas => glyph::DOCK,
        Item::OffscreenWindows => glyph::WORKSPACES,
        Item::MinimizeAnimation | Item::Banners => glyph::BACKDROP,
        Item::Touchpad => glyph::INPUT,
    }
}

/// The page's rows for a reading. Pure, so the wording is testable.
fn rows_for(running: bool, findings: &[Finding], outcome: Option<&Outcome>) -> (Vec<Row>, Vec<Row>) {
    let to_fix = findings.iter().filter(|f| f.verdict == Verdict::Changed).count();
    let to_check = findings.iter().filter(|f| f.verdict == Verdict::Possibly).count();
    let working = matches!(outcome, Some(Outcome::Working(_)));

    let summary = match outcome {
        Some(Outcome::Working(label)) => Row::new(ROW_SUMMARY, format!("{label}…"))
            .with_description("Explorer may restart; the taskbar disappears for a moment"),
        _ if running => Row::new(ROW_SUMMARY, "GroveShell is running")
            .with_description("These changes are in effect on purpose. Quit GroveShell on Home to restore them")
            .with_control(Control::Status { severity: Severity::Ok }),
        Some(Outcome::Done(results)) if results.iter().any(|(_, r)| r.is_err()) => {
            let failed: Vec<String> =
                results.iter().filter_map(|(i, r)| r.as_ref().err().map(|e| format!("{}: {e}", i.title()))).collect();
            Row::new(ROW_SUMMARY, "Some things couldn't be restored")
                .with_description(failed.join("; "))
                .with_control(Control::Status { severity: Severity::Warning })
        }
        _ if to_fix == 0 && to_check == 0 => Row::new(ROW_SUMMARY, "Nothing left behind")
            .with_description("Everything GroveShell changes is back as Windows expects")
            .with_control(Control::Status { severity: Severity::Ok }),
        _ => Row::new(
            ROW_SUMMARY,
            match (to_fix, to_check) {
                (0, n) => format!("{n} setting{} to check", if n == 1 { "" } else { "s" }),
                (n, _) => format!("{n} setting{} left behind by GroveShell", if n == 1 { "" } else { "s" }),
            },
        )
        .with_description("Starting GroveShell again re-applies what it needs, so restoring is always safe")
        .with_control(Control::Status { severity: Severity::Warning }),
    }
    .with_glyph(glyph::ABOUT);

    let mut restore_all = Row::new(ROW_RESTORE_ALL, "Restore everything left behind")
        .with_description("Puts back each item marked as changed by GroveShell; leaves the ones that may be your own choice")
        .with_glyph(glyph::SYNC)
        .with_control(Control::Action { label: "Restore all" });
    if running || working || to_fix == 0 {
        restore_all = restore_all.disabled();
    }

    let mut explorer = Row::new(ROW_RESTART_EXPLORER, "Restart Explorer")
        .with_description("Applies touchpad swipes or taskbar settings Windows hasn't picked up yet")
        .with_glyph(glyph::FOLDER)
        .with_control(Control::Action { label: "Restart" });
    if running || working {
        explorer = explorer.disabled();
    }

    let items = findings
        .iter()
        .enumerate()
        .map(|(index, f)| {
            let row = Row::new(ROW_ITEM_BASE + index as u32, f.item.title())
                .with_description(match f.verdict {
                    Verdict::Possibly => format!("{} (may be your own setting)", f.detail),
                    _ => f.detail.clone(),
                })
                .with_glyph(item_glyph(f.item));
            match f.verdict {
                Verdict::Fine => row.with_control(Control::Status { severity: Severity::Ok }),
                _ if running || working => row.with_control(Control::Action { label: "Restore" }).disabled(),
                _ => row.with_control(Control::Action { label: "Restore" }),
            }
        })
        .collect();

    (vec![summary, restore_all, explorer], items)
}

pub(crate) struct RecoveryPage;

impl RecoveryPage {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Page for RecoveryPage {
    fn cards(&self) -> Vec<Card> {
        let (running, findings) = reading();
        let (top, items) = rows_for(running, &findings, outcome().as_ref());
        vec![
            Card::new(top),
            Card::with_caption("What GroveShell changes", items),
            Card::with_caption(
                "Without Settings",
                vec![Row::new(0, "GroveShell Recovery in the Start menu")
                    .with_description("The same checks in a console window: groveshell-cli doctor")
                    .with_glyph(glyph::CODE)],
            ),
        ]
    }

    fn on_activate(&mut self, id: u32) {
        let (running, findings) = reading();
        if running || busy() {
            return;
        }
        // The next paint must read afresh, after the restore.
        READING.with(|r| *r.borrow_mut() = None);
        match id {
            ROW_RESTORE_ALL => run("Restoring", move || recovery::restore_all(&findings)),
            ROW_RESTART_EXPLORER => run("Restarting Explorer", || vec![(Item::Explorer, recovery::restart_explorer())]),
            id if id >= ROW_ITEM_BASE => {
                if let Some(item) = ITEMS.get((id - ROW_ITEM_BASE) as usize).copied() {
                    run("Restoring", move || vec![(item, recovery::restore(item))]);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(item: Item, verdict: Verdict) -> Finding {
        Finding { item, verdict, detail: "detail".into() }
    }

    fn label(row: &Row) -> Option<&'static str> {
        match row.control {
            Control::Action { label } => Some(label),
            _ => None,
        }
    }

    #[test]
    fn findings_are_listed_in_restore_order() {
        // `on_activate` maps a row back to an item by its index in ITEMS.
        let findings = recovery::ITEMS.map(|i| finding(i, Verdict::Fine));
        let (_, items) = rows_for(false, &findings, None);
        for (index, item) in recovery::ITEMS.iter().enumerate() {
            assert_eq!(items[index].title, item.title());
        }
    }

    #[test]
    fn only_left_behind_items_offer_a_restore() {
        let findings = [finding(Item::Explorer, Verdict::Fine), finding(Item::Touchpad, Verdict::Changed)];
        let (top, items) = rows_for(false, &findings, None);
        assert_eq!(label(&items[0]), None);
        assert_eq!(label(&items[1]), Some("Restore"));
        assert!(top[1].enabled, "restore all is offered");
    }

    #[test]
    fn nothing_restores_while_groveshell_runs() {
        let findings = [finding(Item::TaskbarAutoHide, Verdict::Changed)];
        let (top, items) = rows_for(true, &findings, None);
        assert_eq!(top[0].title, "GroveShell is running");
        assert!(!top[1].enabled && !top[2].enabled && !items[0].enabled);
    }

    #[test]
    fn possibly_items_are_restorable_but_not_part_of_restore_all() {
        let findings = [finding(Item::TaskbarAutoHide, Verdict::Possibly)];
        let (top, items) = rows_for(false, &findings, None);
        assert!(!top[1].enabled, "restore all leaves possibly-yours settings alone");
        assert!(items[0].enabled);
        assert!(items[0].description.as_deref().unwrap().contains("may be your own setting"));
    }
}
