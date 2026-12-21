//! One-shot destinations for shell launches. A shortcut may hand off to
//! an existing process, so allow a brief executable-name fallback.
use std::cell::RefCell;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// A launch still waiting to be matched to its first window.
struct PendingLaunch {
    process_id: u32,
    exe: Option<String>,
    monitor: String,
    workspace_index: usize,
    expires_at: Instant,
}

/// How long a pending launch is kept before being given up on.
const PENDING_LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Pure: drops every expired entry, then finds (and removes) the first
/// entry matching `pid`, returning its target `(monitor, workspace_index)`.
/// Expiry is checked against `now` (passed in, not read internally) so
/// this is testable without waiting on a real clock.
fn take_match_at(
    pending: &mut Vec<PendingLaunch>,
    pid: u32,
    exe: Option<&str>,
    now: Instant,
) -> Option<(String, usize)> {
    pending.retain(|p| p.expires_at > now);
    let i = pending
        .iter()
        .position(|p| pid != 0 && p.process_id == pid)
        .or_else(|| {
            pending.iter().position(|p| {
                p.expires_at.saturating_duration_since(now) >= PENDING_LAUNCH_TIMEOUT - Duration::from_secs(3)
                    && p.exe
                        .as_deref()
                        .zip(exe)
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            })
        })?;
    let p = pending.remove(i);
    Some((p.monitor, p.workspace_index))
}

thread_local! {
    static PENDING: RefCell<Vec<PendingLaunch>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn cursor_target() -> Option<(String, usize)> {
    let monitor = super::monitors::monitor_under_cursor()?;
    super::state::STATE.with(|s| {
        let st = s.try_borrow().ok()?;
        let index = st.as_ref()?.workspaces.get(&monitor)?.current_index();
        Some((monitor, index))
    })
}

pub(crate) fn open(path: &Path, args: Option<&str>, admin: bool, target: Option<(String, usize)>) -> bool {
    let file: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let params = args.map(|a| a.encode_utf16().chain([0]).collect::<Vec<_>>());
    let exe = match path.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("lnk") => super::dock::shortcut_exe_name(path),
        Some(e) if e.eq_ignore_ascii_case("exe") => {
            path.file_name().map(|n| n.to_string_lossy().into_owned())
        }
        _ => None,
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: if admin { w!("runas") } else { w!("open") },
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: params
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // Let cooperative applications create their first frame on the right
    // display. Placement still handles apps that restore saved bounds.
    if let Some((device, _)) = &target {
        use windows::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONULL};
        let displays = super::monitors::monitors_sorted_by_x();
        if let Some(display) = super::monitors::monitor_by_device_name(&displays, device) {
            // SAFETY: the display bounds are a live local from enumeration.
            let monitor = unsafe { MonitorFromRect(&display.rect, MONITOR_DEFAULTTONULL) };
            if !monitor.0.is_null() {
                info.fMask |= windows::Win32::UI::Shell::SEE_MASK_HMONITOR;
                info.Anonymous.hMonitor = windows::Win32::Foundation::HANDLE(monitor.0);
            }
        }
    }
    // SAFETY: strings live through the call. NOCLOSEPROCESS transfers
    // ownership of any returned process handle to this caller.
    let process_id = unsafe {
        if let Err(error) = ShellExecuteExW(&mut info) {
            tracing::warn!(?error, "shell launch failed");
            return false;
        }
        if info.hProcess.is_invalid() {
            0
        } else {
            let pid = windows::Win32::System::Threading::GetProcessId(info.hProcess);
            let _ = windows::Win32::Foundation::CloseHandle(info.hProcess);
            pid
        }
    };
    if let Some((monitor, workspace_index)) = target.filter(|_| process_id != 0 || exe.is_some()) {
        PENDING.with(|p| {
            let mut queue = p.borrow_mut();
            let now = Instant::now();
            queue.retain(|p| p.expires_at > now);
            queue.push(PendingLaunch {
                process_id,
                exe,
                monitor,
                workspace_index,
                expires_at: now + PENDING_LAUNCH_TIMEOUT,
            });
        });
    }
    true
}

pub(crate) fn take_match(pid: u32, exe: Option<&str>) -> Option<(String, usize)> {
    PENDING.with(|p| take_match_at(&mut p.borrow_mut(), pid, exe, Instant::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, monitor: &str, index: usize, expires_at: Instant) -> PendingLaunch {
        PendingLaunch {
            exe: None,
            process_id: pid,
            monitor: monitor.to_string(),
            workspace_index: index,
            expires_at,
        }
    }

    #[test]
    fn take_match_at_finds_and_removes_the_matching_entry() {
        let now = Instant::now();
        let mut pending = vec![entry(111, "MonitorA", 2, now + Duration::from_secs(10))];
        let result = take_match_at(&mut pending, 111, None, now);
        assert_eq!(result, Some(("MonitorA".to_string(), 2)));
        assert!(pending.is_empty());
    }

    #[test]
    fn take_match_at_returns_none_for_no_matching_pid() {
        let now = Instant::now();
        let mut pending = vec![entry(111, "MonitorA", 2, now + Duration::from_secs(10))];
        assert_eq!(take_match_at(&mut pending, 999, None, now), None);
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn take_match_at_ignores_an_expired_entry() {
        let now = Instant::now();
        let past = now.checked_sub(Duration::from_secs(1)).unwrap();
        let mut pending = vec![entry(111, "MonitorA", 2, past)];
        assert_eq!(take_match_at(&mut pending, 111, None, now), None);
        assert!(
            pending.is_empty(),
            "expired entries are dropped even if not matched"
        );
    }

    #[test]
    fn take_match_at_matches_the_first_of_several_by_pid() {
        let now = Instant::now();
        let soon = now + Duration::from_secs(10);
        let mut pending = vec![entry(1, "A", 0, soon), entry(2, "B", 1, soon)];
        assert_eq!(
            take_match_at(&mut pending, 2, None, now),
            Some(("B".to_string(), 1))
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].process_id, 1);
    }

    #[test]
    fn exact_process_beats_handoff_and_name_match_expires_early() {
        let now = Instant::now();
        let mut pending = vec![
            entry(1, "A", 0, now + PENDING_LAUNCH_TIMEOUT),
            entry(2, "B", 1, now + PENDING_LAUNCH_TIMEOUT),
        ];
        pending[0].exe = Some("Browser.exe".into());
        assert_eq!(
            take_match_at(&mut pending, 2, Some("browser.exe"), now),
            Some(("B".into(), 1))
        );
        assert_eq!(
            take_match_at(
                &mut pending,
                3,
                Some("browser.exe"),
                now + Duration::from_secs(4)
            ),
            None
        );
        assert_eq!(
            take_match_at(&mut pending, 3, Some("browser.exe"), now),
            Some(("A".into(), 0))
        );
    }
}
