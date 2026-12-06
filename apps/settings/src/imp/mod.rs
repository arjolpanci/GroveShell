//! Process bootstrap for `groveshell-settings`.

mod autostart;
mod config_store;
mod health;
mod http;
mod nav;
mod pages;
mod process;
mod surface;
mod tray;
mod update;
mod window;

use groveshell_common::Result;
use process::ManagedProcesses;

pub fn run() -> Result<()> {
    // Before any window exists, and before anything reads a DPI. Without
    // it the process is DPI-unaware: `GetDpiForWindow` answers 96
    // everywhere, every `scaled()` becomes the identity, `WM_DPICHANGED`
    // never arrives, and DWM bitmap-stretches the window above 100%
    // scale — blurry text in a settings app whose whole point is looking
    // native. `apps/ui` declares the same context for the same reason.
    // SAFETY: a process-wide setting with no preconditions; failure only
    // means an older Windows that cannot honor it.
    let _ = unsafe {
        windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    };

    let _log_guard = groveshell_common::logging::init("settings")?;

    // The installer's "Start GroveShell when I sign in" option. It runs
    // this as the signed-in user rather than doing it itself, because the
    // elevated installer may be running as a different (admin) account,
    // whose startup entries would not be this user's.
    if std::env::args().any(|arg| arg == "--enable-autostart") {
        config_store::init();
        autostart::set_enabled(true);
        config_store::update(|config| config.general.start_with_windows = true);
        tracing::info!("startup entry enabled for the installer");
        return Ok(());
    }

    tracing::info!("groveshell-settings starting");

    let _single_instance = acquire_single_instance_lock()?;
    tracing::info!("single-instance lock acquired");

    let _job = groveshell_common::jobobject::ShellJob::create_and_join()?;
    tracing::info!("joined shell job object");

    config_store::init();
    tracing::info!(config = ?config_store::current(), "configuration loaded");

    let mut processes = ManagedProcesses::new();
    processes.spawn_all();

    tray::run_message_loop(processes)
}

/// Acquires a session-local named mutex so at most one `groveshell-settings`
/// runs at a time — same pattern as `apps/host`'s own single-instance lock.
fn acquire_single_instance_lock() -> Result<SingleInstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\GroveShell-Settings-SingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: `name` is a valid, NUL-terminated UTF-16 buffer that outlives
    // this call. No security attributes are supplied, so the handle gets
    // default access and is not inheritable.
    let handle: HANDLE = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }
        .map_err(groveshell_common::Error::Windows)?;

    // SAFETY: `GetLastError` reads thread-local state set by the
    // immediately preceding `CreateMutexW` call above, which succeeded.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        tracing::info!("another groveshell-settings instance is already running; asking it to show its window");
        request_existing_instance_show_window();
        std::process::exit(0);
    }

    Ok(SingleInstanceGuard(handle))
}

/// Best-effort: asks whichever instance holds the single-instance mutex
/// to show its settings window, so a second launch (a stray
/// `groveshell-settings.exe`, or `apps/ui`'s top-bar settings button)
/// actually does something visible instead of silently exiting. If the
/// pipe isn't reachable for any reason, this just gives up — the running
/// instance's tray icon is still there as a fallback.
fn request_existing_instance_show_window() {
    let Ok(mut conn) = groveshell_ipc::pipe::connect("groveshell-settings") else {
        return;
    };
    let envelope = groveshell_ipc::Envelope::new(
        "groveshell-settings",
        groveshell_ipc::message_type::SETTINGS_SHOW,
        serde_json::json!({}),
    );
    let _ = groveshell_ipc::framing::write_envelope(&mut conn, &envelope);
}

struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `CreateMutexW` above and is owned
        // exclusively by this guard.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}
