//! Home: whether GroveShell is running, the per-process detail behind
//! that, and whether it starts with Windows.
//!
//! The shell is reported as it is, whoever started it: a process this
//! one did not spawn is found by name (`ManagedProcesses::pid_of`).

use std::cell::RefCell;
use std::time::{Duration, Instant};

use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Row, Severity};

use super::Page;
use crate::imp::autostart;
use crate::imp::health::{host_ping_ok, sample_process};
use crate::imp::tray::toggle_groveshell;

const ROW_STATUS: u32 = 1;
const ROW_TOGGLE_SHELL: u32 = 2;
const ROW_AUTOSTART: u32 = 3;
const ROW_PROCESS_BASE: u32 = 10;

const PROCESSES: [&str; 4] = ["watchdog", "host", "ui", "search"];

/// How long a health reading stays good for.
///
/// `cards()` is called on every paint *and* on every mouse move, wheel
/// notch, click and key press — the window rebuilds its rows rather than
/// caching them. Sampling CPU costs a 200ms sleep per process and the
/// host ping is a synchronous pipe round trip, so reading them inline
/// froze the window under the pointer. They are read at most this often
/// instead, which is far faster than a human reads a status line.
const HEALTH_MAX_AGE: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct HealthSnapshot {
    taken: Instant,
    summary: Result<(), String>,
    processes: Vec<(String, Severity)>,
    running: bool,
}

thread_local! {
    static HEALTH: RefCell<Option<HealthSnapshot>> = const { RefCell::new(None) };
}

/// The current reading, taken afresh only once it is older than
/// [`HEALTH_MAX_AGE`].
fn health() -> HealthSnapshot {
    let fresh = HEALTH.with(|h| {
        h.borrow()
            .as_ref()
            .filter(|s| s.taken.elapsed() < HEALTH_MAX_AGE)
            .cloned()
    });
    if let Some(snapshot) = fresh {
        return snapshot;
    }
    let snapshot = HealthSnapshot {
        taken: Instant::now(),
        summary: health_summary(),
        processes: PROCESSES.iter().map(|name| process_detail(name)).collect(),
        running: crate::imp::tray::is_ui_running(),
    };
    HEALTH.with(|h| *h.borrow_mut() = Some(snapshot.clone()));
    snapshot
}

/// Drops the cached reading, so the next paint shows the new state
/// rather than up to [`HEALTH_MAX_AGE`] of stale one.
pub(crate) fn invalidate_health() {
    HEALTH.with(|h| *h.borrow_mut() = None);
}

pub(crate) struct HomePage;

impl HomePage {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Page for HomePage {
    fn cards(&self) -> Vec<Card> {
        let snapshot = health();
        let running = snapshot.running;

        let status = match (&snapshot.summary, running) {
            _ if crate::imp::tray::is_stopping() => Row::new(ROW_STATUS, "Quitting GroveShell…")
                .with_description("Giving the taskbar back and stopping its processes")
                .with_glyph(glyph::HOME)
                .with_control(Control::Status { severity: Severity::Warning }),
            (Ok(()), _) => Row::new(ROW_STATUS, "GroveShell is running")
                .with_description(format!("version {}", env!("CARGO_PKG_VERSION")))
                .with_glyph(glyph::HOME)
                .with_control(Control::Status { severity: Severity::Ok }),
            (Err(reason), _) => Row::new(ROW_STATUS, "GroveShell isn't fully running")
                .with_description(reason.clone())
                .with_glyph(glyph::HOME)
                .with_control(Control::Status { severity: Severity::Warning }),
        };

        let action = Row::new(
            ROW_TOGGLE_SHELL,
            if running { "Quit GroveShell" } else { "Start GroveShell" },
        )
        .with_description(if running {
            "Stop the shell and bring back the Windows taskbar and Start menu"
        } else {
            "Start the shell and take the screen over from the Windows taskbar"
        })
        .with_glyph(glyph::STARTUP)
        .with_control(Control::Action {
            label: if running { "Quit" } else { "Start" },
        });

        let autostart_row = Row::new(ROW_AUTOSTART, "Start with Windows")
            .with_description("Launch GroveShell when you sign in")
            .with_glyph(glyph::STARTUP)
            .with_control(Control::Toggle { on: autostart::is_enabled() });

        let processes = snapshot
            .processes
            .iter()
            .enumerate()
            .map(|(index, (description, severity))| {
                Row::new(ROW_PROCESS_BASE + index as u32, PROCESSES[index])
                    .with_description(description.clone())
                    .with_glyph(glyph::ABOUT)
                    .with_control(Control::Status { severity: *severity })
            })
            .collect();

        vec![
            Card::new(vec![status, action, autostart_row]),
            Card::with_caption("Processes", processes),
        ]
    }

    fn on_activate(&mut self, id: u32) {
        match id {
            ROW_TOGGLE_SHELL => {
                toggle_groveshell();
                // Starting or stopping the shell is exactly when the
                // cached reading is wrong.
                invalidate_health();
            }
            ROW_AUTOSTART => {
                let next = !autostart::is_enabled();
                autostart::set_enabled(next);
                crate::imp::config_store::update(|config| {
                    config.general.start_with_windows = next;
                });
            }
            _ => {}
        }
    }
}

/// One process's line: pid and resource use when it's alive, so the
/// detail a developer wants is here rather than in the headline.
fn process_detail(name: &str) -> (String, Severity) {
    match crate::imp::tray::pid_for(name) {
        Some(pid) => match sample_process(pid) {
            Some(sample) => (
                format!(
                    "running - pid {pid}, {:.1}% CPU, {:.0} MB",
                    sample.cpu_percent,
                    sample.working_set_bytes as f64 / (1024.0 * 1024.0)
                ),
                Severity::Ok,
            ),
            None => (format!("running - pid {pid}"), Severity::Ok),
        },
        None => ("not running".to_string(), Severity::Warning),
    }
}

fn health_summary() -> Result<(), String> {
    for name in PROCESSES {
        if crate::imp::tray::pid_for(name).is_none() {
            return Err(format!("{name} is not running"));
        }
    }
    if !host_ping_ok(std::time::Duration::from_millis(500)) {
        return Err("host did not respond to ping".to_string());
    }
    Ok(())
}
