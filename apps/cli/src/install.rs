//! Installing GroveShell into Program Files, with its file search service.
//!
//! Runs elevated (`groveshell-cli install|update|uninstall|restart-indexer`),
//! started by Settings or `scripts/deploy.ps1` with a UAC prompt. It only
//! touches machine-wide things: the install folder, the service and its
//! parameters. The per-user startup entry is left to the unelevated
//! caller, because an elevated process approved with another admin's
//! credentials would see that admin's registry hive, not the user's.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_service::service::{
    ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const SERVICE_NAME: &str = "GroveShellIndexer";
const DISPLAY_NAME: &str = "GroveShell File Search";
const DESCRIPTION: &str = "Reads NTFS file tables and change journals for GroveShell's file search. Read-only; answers only GroveShell.";
const PARAMETERS_KEY: &str = r"SYSTEM\CurrentControlSet\Services\GroveShellIndexer\Parameters";
/// How long a locked file is retried before giving up.
const COPY_RETRY: Duration = Duration::from_secs(5);
const STOP_WAIT: Duration = Duration::from_secs(15);

pub type Result<T> = std::result::Result<T, String>;

pub fn files_to_copy() -> &'static [&'static str] {
    &[
        "groveshell-settings.exe",
        "groveshell-watchdog.exe",
        "groveshell-host.exe",
        "groveshell-ui.exe",
        "groveshell-search.exe",
        "groveshell-indexer.exe",
        "groveshell-cli.exe",
    ]
}

pub fn install_dir_under(program_files: &Path) -> PathBuf {
    program_files.join("GroveShell")
}

pub fn install_dir() -> Result<PathBuf> {
    std::env::var_os("ProgramFiles")
        .map(|pf| install_dir_under(Path::new(&pf)))
        .ok_or_else(|| "ProgramFiles is not set".to_string())
}

/// Whether a `Run` value (`"C:\…\groveshell-settings.exe" --tray`, quoted
/// or not) starts a program inside `install_dir`.
pub fn run_entry_points_into(value: &str, install_dir: &Path) -> bool {
    let value = value.trim();
    let exe = match value.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or_default().to_string(),
        None => {
            let lower = value.to_lowercase();
            match lower.find(".exe") {
                Some(end) => value[..end + 4].to_string(),
                None => value.to_string(),
            }
        }
    };
    Path::new(&exe)
        .parent()
        .is_some_and(|parent| parent.to_string_lossy().to_lowercase() == install_dir.to_string_lossy().to_lowercase())
}

/// Whether this process runs with an elevated token.
pub fn is_elevated() -> bool {
    // SAFETY: the token handle is closed before returning; the output is a
    // local struct of the size passed.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn copy_files(source: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest).map_err(|e| format!("could not create {}: {e}", dest.display()))?;
    // Installing from the install folder itself (turning file search back
    // on from the installed copy): the files are already in place, and
    // copying a running program onto itself would fail.
    if let (Ok(a), Ok(b)) = (source.canonicalize(), dest.canonicalize()) {
        if a == b {
            return Ok(());
        }
    }
    for name in files_to_copy() {
        let from = source.join(name);
        if !from.exists() {
            return Err(format!("{} is missing from {}", name, source.display()));
        }
        let to = dest.join(name);
        let started = Instant::now();
        loop {
            match std::fs::copy(&from, &to) {
                Ok(_) => break,
                Err(e) if started.elapsed() < COPY_RETRY => {
                    tracing::debug!(file = name, error = %e, "copy failed, retrying");
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    return Err(format!("could not replace {} ({e}); is GroveShell still running from there?", to.display()))
                }
            }
        }
    }
    Ok(())
}

fn write_parameters(install_dir: &Path, user_sid: &str) -> Result<()> {
    let key_name: Vec<u16> = PARAMETERS_KEY.encode_utf16().chain(std::iter::once(0)).collect();
    let mut key = HKEY::default();
    // SAFETY: the strings are nul-terminated; the key is closed below.
    unsafe {
        RegCreateKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(key_name.as_ptr()), 0, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None)
            .ok()
            .map_err(|e| format!("could not create the service parameters key: {e}"))?;
        let set = |name: &str, value: &str| {
            let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let data: Vec<u8> = value.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
            RegSetValueExW(key, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(&data)).ok()
        };
        let result = set("InstallDir", &install_dir.to_string_lossy()).and_then(|()| set("UserSid", user_sid));
        let _ = RegCloseKey(key);
        result.map_err(|e| format!("could not write the service parameters: {e}"))
    }
}

fn service_info(install_dir: &Path) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: install_dir.join("groveshell-indexer.exe"),
        launch_arguments: vec![],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    }
}

fn manager() -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| format!("could not open the service manager: {e}"))
}

fn service_access() -> ServiceAccess {
    ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP | ServiceAccess::CHANGE_CONFIG | ServiceAccess::DELETE
}

fn stop_service(service: &windows_service::service::Service) -> Result<()> {
    let status = service.query_status().map_err(|e| format!("could not query the service: {e}"))?;
    if status.current_state == ServiceState::Stopped {
        return Ok(());
    }
    let _ = service.stop();
    let started = Instant::now();
    while started.elapsed() < STOP_WAIT {
        if service.query_status().map(|s| s.current_state == ServiceState::Stopped).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("the file search service did not stop".to_string())
}

/// Copies GroveShell from `source` into Program Files and installs and
/// starts the file search service for `user_sid`. Over an existing
/// install it behaves like [`update`] (and records the new user).
pub fn install(source: &Path, user_sid: &str) -> Result<()> {
    let dir = install_dir()?;
    let manager = manager()?;
    if let Ok(existing) = manager.open_service(SERVICE_NAME, service_access()) {
        stop_service(&existing)?;
    }
    copy_files(source, &dir)?;
    let service = match manager.open_service(SERVICE_NAME, service_access()) {
        Ok(service) => {
            service.change_config(&service_info(&dir)).map_err(|e| format!("could not update the service: {e}"))?;
            service
        }
        Err(_) => manager
            .create_service(&service_info(&dir), service_access())
            .map_err(|e| format!("could not create the service: {e}"))?,
    };
    let _ = service.set_description(DESCRIPTION);
    write_parameters(&dir, user_sid)?;
    service.start::<&str>(&[]).map_err(|e| format!("could not start the service: {e}"))?;
    Ok(())
}

/// Replaces the installed files with those in `source` and restarts the
/// service. The shell must not be running from the install folder.
pub fn update(source: &Path) -> Result<()> {
    let dir = install_dir()?;
    let manager = manager()?;
    let service = manager
        .open_service(SERVICE_NAME, service_access())
        .map_err(|_| "GroveShell is not installed; use install".to_string())?;
    stop_service(&service)?;
    copy_files(source, &dir)?;
    service.start::<&str>(&[]).map_err(|e| format!("could not start the service: {e}"))?;
    Ok(())
}

/// Restarts the file search service, for when it is out of step with the
/// installed files.
pub fn restart_indexer() -> Result<()> {
    let manager = manager()?;
    let service = manager
        .open_service(SERVICE_NAME, service_access())
        .map_err(|_| "the file search service is not installed".to_string())?;
    stop_service(&service)?;
    service.start::<&str>(&[]).map_err(|e| format!("could not start the service: {e}"))
}

/// Stops and removes the file search service only, leaving GroveShell
/// installed and starting as before: what switching file search off in
/// Settings does.
pub fn remove_indexer() -> Result<()> {
    let manager = manager()?;
    let Ok(service) = manager.open_service(SERVICE_NAME, service_access()) else { return Ok(()) };
    stop_service(&service)?;
    service.delete().map_err(|e| format!("could not remove the service: {e}"))
}

/// Older UIs launch the installed CLI to restart Explorer on shutdown.
/// That process outlives the UI and can hold its image for over 30 s.
/// Probe the actual destination without creating, truncating or writing
/// it. Waiting by process name would also wait on Setup's own temp CLI.
fn wait_for_installed_cli(dir: &Path, timeout: Duration) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let path = dir.join("groveshell-cli.exe");
    let started = Instant::now();
    loop {
        match std::fs::OpenOptions::new().write(true).share_mode(0).open(&path) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                let left = timeout.saturating_sub(started.elapsed());
                if left.is_zero() {
                    return Err(format!("cannot replace {} after {timeout:?}: {e}", path.display()));
                }
                std::thread::sleep(left.min(Duration::from_millis(200)));
            }
        }
    }
}

/// Before the installer replaces the files: GroveShell stopped, and the
/// file search service (if installed) stopped so its exe is not locked.
pub fn prepare_update() -> Result<()> {
    crate::quit::quit();
    // Leave the indexer running if the helper cannot be replaced.
    wait_for_installed_cli(&install_dir()?, Duration::from_secs(60))?;
    let manager = manager()?;
    match manager.open_service(SERVICE_NAME, service_access()) {
        Ok(service) => stop_service(&service),
        Err(_) => Ok(()),
    }
}

/// After the installer has replaced the files: the file search service,
/// if installed, started again on the new exe.
pub fn finish_update() -> Result<()> {
    let manager = manager()?;
    let Ok(service) = manager.open_service(SERVICE_NAME, service_access()) else { return Ok(()) };
    service.start::<&str>(&[]).map_err(|e| format!("could not start the service: {e}"))
}

/// Before the installer removes the files: GroveShell stopped, the file
/// search service removed, and the startup entry dropped if it starts
/// this copy. The uninstaller deletes the folder itself.
pub fn pre_uninstall() -> Result<()> {
    crate::quit::quit();
    remove_indexer()?;
    remove_run_entry_into(&install_dir()?);
    Ok(())
}

/// Stops and removes the service and the install folder. Files still in
/// use are deleted at the next restart.
pub fn uninstall() -> Result<()> {
    let dir = install_dir()?;
    if let Ok(manager) = manager() {
        if let Ok(service) = manager.open_service(SERVICE_NAME, service_access()) {
            stop_service(&service)?;
            service.delete().map_err(|e| format!("could not remove the service: {e}"))?;
        }
    }
    remove_run_entry_into(&dir);
    if dir.exists() && std::fs::remove_dir_all(&dir).is_err() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if std::fs::remove_file(&path).is_err() {
                schedule_delete(&path);
            }
        }
        if std::fs::remove_dir(&dir).is_err() {
            schedule_delete(&dir);
        }
    }
    Ok(())
}

/// Removes the `GroveShell` startup entry if it starts the copy being
/// uninstalled. Best effort: this is the elevated process's own hive,
/// which is the user's when they approved the prompt themselves.
/// Settings removes it in the user's own context as well.
fn remove_run_entry_into(dir: &Path) {
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let key: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Run".encode_utf16().chain(std::iter::once(0)).collect();
    let value: Vec<u16> = "GroveShell".encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: the strings are nul-terminated; `buf` holds `size` bytes.
    unsafe {
        let read = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        );
        if read.is_err() {
            return;
        }
        buf.truncate((size as usize / 2).saturating_sub(1));
        if run_entry_points_into(&String::from_utf16_lossy(&buf), dir) {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(value.as_ptr()));
        }
    }
}

fn schedule_delete(path: &Path) {
    let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is nul-terminated; a null target means "delete".
    unsafe {
        let _ = MoveFileExW(PCWSTR(wide.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn setup_checks_only_the_installed_helper_and_never_changes_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("groveshell-cli.exe");
        wait_for_installed_cli(dir.path(), Duration::ZERO).unwrap();
        assert!(!cli.exists());
        std::fs::write(&cli, b"old version").unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&cli).unwrap();
        assert!(wait_for_installed_cli(dir.path(), Duration::ZERO).is_err());
        drop(lock);
        wait_for_installed_cli(dir.path(), Duration::ZERO).unwrap();
        assert_eq!(std::fs::read(cli).unwrap(), b"old version");
    }

    #[test]
    fn running_helper_blocks_setup_until_it_exits() {
        use std::process::{Command, Stdio};
        // A copy of this test binary holds an actual Windows executable
        // image open until the parent closes its stdin. No shell is stopped.
        if std::env::var_os("GROVE_TEST_CLI_CHILD").is_some() {
            let _ = std::io::stdin().read_line(&mut String::new());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("groveshell-cli.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &cli).unwrap();
        let mut child = Command::new(cli)
            .args(["--exact", "install::tests::running_helper_blocks_setup_until_it_exits"])
            .env("GROVE_TEST_CLI_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let blocked = wait_for_installed_cli(dir.path(), Duration::ZERO);
        drop(child.stdin.take());
        let released = wait_for_installed_cli(dir.path(), Duration::from_secs(10));
        assert!(child.wait().unwrap().success());
        assert!(blocked.is_err());
        released.unwrap();
    }

    #[test]
    fn every_shell_executable_is_copied() {
        assert_eq!(
            files_to_copy(),
            &[
                "groveshell-settings.exe",
                "groveshell-watchdog.exe",
                "groveshell-host.exe",
                "groveshell-ui.exe",
                "groveshell-search.exe",
                "groveshell-indexer.exe",
                "groveshell-cli.exe",
            ]
        );
    }

    #[test]
    fn the_install_folder_is_under_program_files() {
        let dir = install_dir_under(Path::new(r"C:\Program Files"));
        assert_eq!(dir, Path::new(r"C:\Program Files\GroveShell"));
    }

    #[test]
    fn installing_from_the_install_folder_leaves_the_files_alone() {
        // Turning file search back on from the installed copy installs from
        // where it already is; the files must not be copied onto themselves.
        let dir = tempfile::tempdir().unwrap();
        for name in files_to_copy() {
            std::fs::write(dir.path().join(name), name.as_bytes()).unwrap();
        }
        copy_files(dir.path(), dir.path()).unwrap();
        for name in files_to_copy() {
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), name.as_bytes());
        }
    }

    #[test]
    fn run_entries_are_recognised_quoted_or_not() {
        let dir = Path::new(r"C:\Program Files\GroveShell");
        assert!(run_entry_points_into(r#""C:\Program Files\GroveShell\groveshell-settings.exe""#, dir));
        assert!(run_entry_points_into(r"c:\program files\groveshell\groveshell-settings.exe", dir));
        assert!(run_entry_points_into(r#""C:\Program Files\GroveShell\groveshell-settings.exe" --tray"#, dir));
        assert!(!run_entry_points_into(r"D:\dev\GroveShell\target\release\groveshell-settings.exe", dir));
        assert!(!run_entry_points_into(r"C:\Program Files\GroveShellOld\groveshell-settings.exe", dir));
    }
}
