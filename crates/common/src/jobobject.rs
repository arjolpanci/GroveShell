#![cfg(windows)]

//! A single named Windows job object that the host process joins at
//! startup and the watchdog can terminate by name from a different
//! process, without needing a shared handle. See `docs/PROJECT_PLAN.md`
//! §13.3 — this intentionally does not set `KILL_ON_JOB_CLOSE` yet.

use crate::{Error, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, OpenJobObjectW,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK,
};
use windows::Win32::System::Threading::GetCurrentProcess;

/// `JOB_OBJECT_ALL_ACCESS` from WinNT.h (`STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 0x1F`).
/// Not exposed by the `windows` crate's metadata, so it's inlined here.
const JOB_OBJECT_ALL_ACCESS: u32 = 0x001F_001F;

/// Session-global job object name. Processes across the GroveShell shell
/// share this single job so the watchdog can find and terminate the whole
/// tree without holding a live handle from the host's process.
const JOB_NAME: &str = "Local\\GroveShell-ShellJob";

/// `CREATE_BREAKAWAY_FROM_JOB`, for `CommandExt::creation_flags`: starts a
/// child outside the shell job, so the watchdog's recovery (which
/// terminates the job) leaves it running. Used for `groveshell-search`,
/// whose failures must never count as the shell's.
pub const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Lets processes in `job` start children outside it with
/// [`CREATE_BREAKAWAY_FROM_JOB`]. Keeps every other limit as it is.
pub fn allow_breakaway(job: HANDLE) -> Result<()> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
    // SAFETY: `info` is a local struct of the size passed, for both calls.
    unsafe {
        QueryInformationJobObject(job, JobObjectExtendedLimitInformation, &mut info as *mut _ as *mut _, size, None)
            .map_err(Error::Windows)?;
        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, size)
            .map_err(Error::Windows)?;
    }
    Ok(())
}

/// Handle to a job object this process has joined. Dropping it does not
/// terminate the job (no `KILL_ON_JOB_CLOSE`); it only closes this
/// process's handle to it.
pub struct ShellJob(HANDLE);

impl ShellJob {
    /// Creates (or opens, if it already exists) the shared shell job
    /// object and assigns the *current* process to it. Call this once,
    /// early in `main`, before spawning any child processes that should
    /// share the same crash-recovery boundary.
    pub fn create_and_join() -> Result<Self> {
        let name = to_wide(JOB_NAME);

        // SAFETY: `name` is a valid, NUL-terminated UTF-16 buffer that
        // outlives this call (it's a local that isn't dropped until after
        // the call returns). No security attributes are supplied, so the
        // handle gets default access and is not inheritable.
        let handle: HANDLE =
            unsafe { CreateJobObjectW(None, PCWSTR(name.as_ptr())) }.map_err(Error::Windows)?;

        // Whichever shell process gets here first creates the job; each
        // sets this, so it holds however they start.
        if let Err(e) = allow_breakaway(handle) {
            tracing::warn!(error = ?e, "the shell job will not allow breakaway");
        }

        // SAFETY: `handle` was just created above and is a valid job
        // object handle owned by this call frame; `GetCurrentProcess()`
        // returns the pseudo-handle for the calling process, which is
        // always valid and requires no cleanup.
        unsafe { AssignProcessToJobObject(handle, GetCurrentProcess()) }.map_err(Error::Windows)?;

        Ok(Self(handle))
    }

    /// Opens the shared shell job object by name from any process (e.g.
    /// the watchdog, which never joins it itself) and terminates every
    /// process currently in it. Used as the watchdog's recovery hammer
    /// when the host stops responding.
    pub fn terminate_by_name() -> Result<()> {
        let name = to_wide(JOB_NAME);

        // SAFETY: `name` is a valid, NUL-terminated UTF-16 buffer that
        // outlives this call. `JOB_OBJECT_ALL_ACCESS` requests full access
        // to an existing, already-named job object; `false` means the
        // returned handle is not inheritable by child processes.
        let handle: HANDLE =
            unsafe { OpenJobObjectW(JOB_OBJECT_ALL_ACCESS, false, PCWSTR(name.as_ptr())) }
                .map_err(Error::Windows)?;

        // SAFETY: `handle` was just opened above with terminate access
        // (implied by `JOB_OBJECT_ALL_ACCESS`) and is valid for the
        // duration of this call.
        let result = unsafe { TerminateJobObject(handle, 1) }.map_err(Error::Windows);

        // SAFETY: `handle` was opened by this function and is not used
        // after this point on any path; it must be closed here to avoid
        // leaking a handle on every call (e.g. every watchdog recovery).
        unsafe {
            let _ = CloseHandle(handle);
        }

        result?;
        Ok(())
    }
}

impl Drop for ShellJob {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `CreateJobObjectW` in
        // `create_and_join` and is owned exclusively by this `ShellJob`;
        // nothing else closes it, and this `Drop` impl runs at most once
        // per instance. Closing this process's handle does not terminate
        // the job (no `KILL_ON_JOB_CLOSE` is set) — see the struct doc
        // comment.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::JobObjects::IsProcessInJob;

    #[test]
    fn a_child_started_with_breakaway_leaves_the_job() {
        // SAFETY: an anonymous job, joined by this test process (harmless:
        // no kill-on-close) and closed by the test's end.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).expect("job");
            allow_breakaway(job).expect("allow breakaway");
            AssignProcessToJobObject(job, GetCurrentProcess()).expect("join");
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "ping -n 2 127.0.0.1 >nul"])
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                .spawn()
                .expect("spawn with breakaway");
            let mut inside = windows::Win32::Foundation::BOOL(1);
            IsProcessInJob(HANDLE(child.as_raw_handle() as *mut _), job, &mut inside).expect("query");
            let _ = child.wait();
            let _ = CloseHandle(job);
            assert!(!inside.as_bool(), "the child is still in the job");
        }
    }
}
