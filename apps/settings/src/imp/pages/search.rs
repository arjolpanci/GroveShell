//! Search settings: file search on or off, its state per drive, and
//! clearing what search remembers.
//!
//! Turning file search on installs GroveShell into Program Files with its
//! indexer service (one administrator prompt, run by an elevated
//! `groveshell-cli`), then hands over to the installed copy. The state
//! rows are read from `groveshell-search` on a background thread and
//! cached briefly: the window rebuilds its rows on every mouse move, and a
//! pipe round trip there would make it stutter.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use groveshell_search_core::protocol::{SearchState, StatusPayload, VolumeStatus};
use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Row, Severity};

use super::Page;

const ROW_FILE_SEARCH: u32 = 1;
const ROW_RESTART: u32 = 2;
const ROW_NOTE: u32 = 3;
const ROW_CLEAR: u32 = 4;
const ROW_VOLUME_BASE: u32 = 100;

const STATUS_MAX_AGE: Duration = Duration::from_secs(2);

/// What the page shows, decided from the search state alone (see
/// [`rows_for`]) so it can be tested without a running service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// The "File search" switch: on when the service is installed.
    Toggle(bool),
    /// One drive's indexing state.
    Volume(String, VolumeStatus),
    /// The service is installed but stopped or out of step: offer a restart.
    RestartService,
    /// This copy is not the installed one, so the service won't answer it.
    InstallNote,
    /// The service is installed but `groveshell-search` isn't answering.
    Unreachable,
    ClearHistory,
}

pub(crate) fn rows_for(status: Option<&StatusPayload>, installed: bool) -> Vec<RowKind> {
    let mut rows = vec![RowKind::Toggle(installed)];
    if installed {
        match status {
            None => rows.push(RowKind::Unreachable),
            Some(s) => match s.state {
                SearchState::NeedsUpdate | SearchState::ServiceMissing => rows.push(RowKind::RestartService),
                SearchState::NeedsInstalledCopy => rows.push(RowKind::InstallNote),
                SearchState::Ready | SearchState::Indexing => {
                    rows.extend(s.volumes.iter().map(|(mount, v)| RowKind::Volume(mount.clone(), *v)))
                }
            },
        }
    }
    rows.push(RowKind::ClearHistory);
    rows
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(crate) fn volume_text(status: VolumeStatus) -> String {
    match status {
        VolumeStatus::Ready { entries } => format!("{} files and folders", thousands(entries)),
        VolumeStatus::Indexing { done } => format!("Indexing… {} so far", thousands(done)),
        VolumeStatus::Fallback => "Indexed without the service (not NTFS)".to_string(),
    }
}

static STATUS: Mutex<Option<(Instant, Option<StatusPayload>)>> = Mutex::new(None);
static REFRESHING: AtomicBool = AtomicBool::new(false);
/// A one-line result of the last install/uninstall/restart, if any.
static LAST_ACTION: Mutex<Option<String>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// The cached search status, refreshed in the background when stale.
fn status() -> Option<StatusPayload> {
    let cached = STATUS.lock().ok().and_then(|s| s.clone());
    let stale = cached.as_ref().map_or(true, |(t, _)| t.elapsed() > STATUS_MAX_AGE);
    if stale && !REFRESHING.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            let fresh = query_status();
            if let Ok(mut s) = STATUS.lock() {
                *s = Some((Instant::now(), fresh));
            }
            REFRESHING.store(false, Ordering::SeqCst);
        });
    }
    cached.and_then(|(_, s)| s)
}

fn query_status() -> Option<StatusPayload> {
    let mut conn = groveshell_ipc::pipe::connect("groveshell-search").ok()?;
    let ask = groveshell_ipc::Envelope::new(
        "groveshell-settings",
        groveshell_ipc::message_type::SEARCH_STATUS,
        serde_json::Value::Null,
    );
    groveshell_ipc::framing::write_envelope(&mut conn, &ask).ok()?;
    let reply = groveshell_ipc::framing::read_envelope(&mut conn).ok()?;
    serde_json::from_value(reply.payload).ok()
}

/// Whether the `GroveShellIndexer` service is installed.
pub(crate) fn service_installed() -> bool {
    use windows::core::w;
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
    };
    // SAFETY: handles are closed before returning.
    unsafe {
        let Ok(manager) = OpenSCManagerW(windows::core::PCWSTR::null(), windows::core::PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let service = OpenServiceW(manager, w!("GroveShellIndexer"), SERVICE_QUERY_STATUS);
        let installed = service.is_ok();
        if let Ok(service) = service {
            let _ = CloseServiceHandle(service);
        }
        let _ = CloseServiceHandle(manager);
        installed
    }
}

/// The current user's SID, as `S-1-5-21-…`.
fn current_user_sid() -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: the token and the SID string are freed before returning;
    // the buffer is sized by the first call.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buf = vec![0u8; size as usize];
        let ok = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), size, &mut size).is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = windows::core::PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).ok()?;
        let sid = text.to_string().ok();
        let _ = LocalFree(HLOCAL(text.0 as *mut _));
        sid
    }
}

fn own_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// Runs `groveshell-cli <args>` elevated (one UAC prompt) and waits for it.
/// Returns its exit code, or `None` if it never started (prompt declined).
fn run_cli_elevated(args: &str) -> Option<u32> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let cli = own_dir()?.join("groveshell-cli.exe");
    let file: Vec<u16> = cli.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let params: Vec<u16> = args.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call; the process handle is closed
    // after waiting on it.
    unsafe {
        ShellExecuteExW(&mut info).ok()?;
        if info.hProcess.is_invalid() {
            return None;
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Some(code)
    }
}

/// Runs an elevated step on a background thread, so the window keeps
/// painting while the user answers the prompt and the files copy.
fn in_background(step: impl FnOnce() -> String + Send + 'static) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let outcome = step();
        if let Ok(mut last) = LAST_ACTION.lock() {
            *last = Some(outcome);
        }
        if let Ok(mut s) = STATUS.lock() {
            *s = None;
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

fn turn_on() {
    let (Some(source), Some(sid)) = (own_dir(), current_user_sid()) else {
        set_outcome("Could not work out where GroveShell is or who you are");
        return;
    };
    in_background(move || {
        let args = format!("install --source \"{}\" --user-sid {sid}", source.display());
        match run_cli_elevated(&args) {
            Some(0) => {
                // Run the installed copy from now on: the service only
                // answers it.
                crate::imp::tray::post_switch_to_installed();
                "Installed. Switching to the installed copy…".to_string()
            }
            Some(code) => format!("Installing failed (code {code}); see the cli log"),
            None => "Installing was cancelled".to_string(),
        }
    });
}

/// What switching file search off runs: the service goes, GroveShell
/// stays installed and keeps starting with Windows.
const TURN_OFF_ARGS: &str = "remove-indexer";

fn turn_off() {
    in_background(|| match run_cli_elevated(TURN_OFF_ARGS) {
        Some(0) => "File search is off. GroveShell stays installed".to_string(),
        Some(code) => format!("Removing failed (code {code}); see the cli log"),
        None => "Removing was cancelled".to_string(),
    });
}

fn restart_service() {
    in_background(|| match run_cli_elevated("restart-indexer") {
        Some(0) => "File search restarted".to_string(),
        Some(code) => format!("Restarting failed (code {code}); see the cli log"),
        None => "Restart was cancelled".to_string(),
    });
}

fn clear_history() {
    if let Ok(dir) = groveshell_common::paths::data_dir() {
        let _ = std::fs::remove_file(dir.join("search-usage.json"));
        let _ = std::fs::remove_file(dir.join("search-usage-files.json"));
    }
    // Both processes keep what they've learnt in memory as well.
    for pipe in ["groveshell-search", "groveshell-ui"] {
        if let Ok(mut conn) = groveshell_ipc::pipe::connect(pipe) {
            let msg = groveshell_ipc::Envelope::new(
                "groveshell-settings",
                groveshell_ipc::message_type::SEARCH_CLEAR_HISTORY,
                serde_json::Value::Null,
            );
            let _ = groveshell_ipc::framing::write_envelope(&mut conn, &msg);
        }
    }
    set_outcome("Search history cleared");
}

fn set_outcome(text: &str) {
    if let Ok(mut last) = LAST_ACTION.lock() {
        *last = Some(text.to_string());
    }
}

pub(crate) struct SearchPage;

impl SearchPage {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Page for SearchPage {
    fn cards(&self) -> Vec<Card> {
        let installed = service_installed();
        let status = status();
        let busy = BUSY.load(Ordering::SeqCst);
        let mut main = Vec::new();
        let mut drives = Vec::new();
        let mut volume_index = 0;
        for kind in rows_for(status.as_ref(), installed) {
            match kind {
                RowKind::Toggle(on) => {
                    let description = if busy {
                        "Working… (answer the administrator prompt if one is waiting)".to_string()
                    } else if on {
                        "Files and folders on every drive show up in the overview's search. Switching this off removes the indexing service only".to_string()
                    } else {
                        "Find files on every drive, like Everything. Installs GroveShell into Program Files and asks for administrator rights once".to_string()
                    };
                    let mut row = Row::new(ROW_FILE_SEARCH, "File search")
                        .with_description(description)
                        .with_glyph(glyph::SEARCH)
                        .with_control(Control::Toggle { on });
                    row.enabled = !busy;
                    main.push(row);
                }
                RowKind::RestartService => main.push(
                    Row::new(ROW_RESTART, "File search isn't running")
                        .with_description("The service is stopped or out of step with this version")
                        .with_glyph(glyph::WARNING)
                        .with_control(Control::Action { label: "Restart" }),
                ),
                RowKind::InstallNote => main.push(
                    Row::new(ROW_NOTE, "This isn't the installed copy")
                        .with_description("File search only answers GroveShell in Program Files. Start that copy, or run scripts\\deploy.ps1 to install this build")
                        .with_glyph(glyph::WARNING)
                        .with_control(Control::Status { severity: Severity::Warning }),
                ),
                RowKind::Unreachable => main.push(
                    Row::new(ROW_NOTE, "Search isn't answering")
                        .with_description("groveshell-search is not running; start GroveShell from the Home page")
                        .with_glyph(glyph::WARNING)
                        .with_control(Control::Status { severity: Severity::Warning }),
                ),
                RowKind::Volume(mount, v) => {
                    let severity = if matches!(v, VolumeStatus::Indexing { .. }) { Severity::Warning } else { Severity::Ok };
                    drives.push(
                        Row::new(ROW_VOLUME_BASE + volume_index, mount)
                            .with_description(volume_text(v))
                            .with_glyph(glyph::ABOUT)
                            .with_control(Control::Status { severity }),
                    );
                    volume_index += 1;
                }
                RowKind::ClearHistory => {}
            }
        }
        if let Some(outcome) = LAST_ACTION.lock().ok().and_then(|l| l.clone()) {
            main.push(Row::new(ROW_NOTE + 50, outcome).with_control(Control::None));
        }
        let history = Row::new(ROW_CLEAR, "Clear search history")
            .with_description("Search ranks what you open often higher. This forgets it; what you type is never kept")
            .with_glyph(glyph::SEARCH)
            .with_control(Control::Action { label: "Clear" });

        let mut cards = vec![Card::new(main)];
        if !drives.is_empty() {
            cards.push(Card::with_caption("Drives", drives));
        }
        cards.push(Card::with_caption("History", vec![history]));
        cards
    }

    fn on_activate(&mut self, id: u32) {
        match id {
            ROW_FILE_SEARCH if !BUSY.load(Ordering::SeqCst) => {
                if service_installed() {
                    turn_off();
                } else {
                    turn_on();
                }
            }
            ROW_RESTART => restart_service(),
            ROW_CLEAR => clear_history(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::protocol::{SearchState, StatusPayload, VolumeStatus};

    fn status(state: SearchState, volumes: Vec<(&str, VolumeStatus)>) -> StatusPayload {
        StatusPayload { state, volumes: volumes.into_iter().map(|(m, s)| (m.to_string(), s)).collect() }
    }

    #[test]
    fn not_installed_offers_only_the_switch_and_history() {
        assert_eq!(rows_for(None, false), vec![RowKind::Toggle(false), RowKind::ClearHistory]);
        assert_eq!(
            rows_for(Some(&status(SearchState::NeedsInstalledCopy, vec![])), false),
            vec![RowKind::Toggle(false), RowKind::ClearHistory]
        );
    }

    #[test]
    fn a_ready_install_lists_each_drive() {
        let s = status(SearchState::Ready, vec![("C:\\", VolumeStatus::Ready { entries: 1_200_000 }), ("E:\\", VolumeStatus::Fallback)]);
        assert_eq!(
            rows_for(Some(&s), true),
            vec![
                RowKind::Toggle(true),
                RowKind::Volume("C:\\".into(), VolumeStatus::Ready { entries: 1_200_000 }),
                RowKind::Volume("E:\\".into(), VolumeStatus::Fallback),
                RowKind::ClearHistory,
            ]
        );
    }

    #[test]
    fn an_out_of_date_or_stopped_service_offers_a_restart() {
        assert!(rows_for(Some(&status(SearchState::NeedsUpdate, vec![])), true).contains(&RowKind::RestartService));
        assert!(rows_for(Some(&status(SearchState::ServiceMissing, vec![])), true).contains(&RowKind::RestartService));
    }

    #[test]
    fn running_a_build_folder_copy_explains_itself() {
        assert!(rows_for(Some(&status(SearchState::NeedsInstalledCopy, vec![])), true).contains(&RowKind::InstallNote));
    }

    #[test]
    fn an_unreachable_search_process_is_reported() {
        assert!(rows_for(None, true).contains(&RowKind::Unreachable));
    }

    #[test]
    fn switching_file_search_off_removes_only_the_service() {
        // Not `uninstall`: that deletes GroveShell itself at the next reboot.
        assert_eq!(TURN_OFF_ARGS, "remove-indexer");
    }

    #[test]
    fn entry_counts_read_naturally() {
        assert_eq!(volume_text(VolumeStatus::Ready { entries: 1_234_567 }), "1,234,567 files and folders");
        assert_eq!(volume_text(VolumeStatus::Indexing { done: 5_000 }), "Indexing… 5,000 so far");
    }
}
