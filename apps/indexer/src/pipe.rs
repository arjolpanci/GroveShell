//! The service's pipe: who may connect, and what they may ask.
//!
//! Two locks, both required. The pipe's DACL lets only SYSTEM and the
//! user who installed GroveShell open it at all. Then each connection's
//! client process must be the installed `groveshell-search.exe`, by full
//! image path inside the install folder, which ordinary processes cannot
//! write to. Anything else is disconnected before a single request is
//! read. The protocol itself (see `groveshell_search_core::protocol`)
//! only reads file-name metadata: there is nothing to write, run or open.

use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use groveshell_search_core::journal::JournalRecord;
use groveshell_search_core::protocol::{
    read_request, write_frame, IndexerRequest, IndexerResponse, INDEXER_PROTOCOL_VERSION,
};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PeekNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::volume;

/// The service pipe's full name. Fixed and global, not scoped by user name
/// like `crates/ipc`'s pipes: the service runs as SYSTEM.
pub const PIPE_PATH: &str = r"\\.\pipe\groveshell-indexer";
/// Records per frame while enumerating.
const BATCH: usize = 50_000;
const SEARCH_EXE: &str = "groveshell-search.exe";

/// What the installer recorded for the service.
#[derive(Clone, Debug)]
pub struct ServiceParams {
    pub install_dir: PathBuf,
    pub user_sid: String,
}

/// Whether `client_image` is the search process inside `install_dir`.
pub fn client_allowed(client_image: &Path, install_dir: &Path) -> bool {
    let expected = install_dir.join(SEARCH_EXE);
    client_image.as_os_str().to_string_lossy().to_lowercase() == expected.as_os_str().to_string_lossy().to_lowercase()
}

/// The pipe's security descriptor: full access for SYSTEM, read/write for
/// the installing user, nobody else, protected from inheritance. `None`
/// for a SID that isn't one (it is pasted into SDDL, so it must not be
/// able to add clauses of its own).
pub fn pipe_sddl(user_sid: &str) -> Option<String> {
    let well_formed = user_sid.starts_with("S-1-")
        && user_sid.len() > 4
        && user_sid.chars().all(|c| c.is_ascii_digit() || c == '-' || c == 'S');
    well_formed.then(|| format!("D:P(A;;GA;;;SY)(A;;GRGW;;;{user_sid})"))
}

/// Serves clients until `stop` is set. Blocks; one thread per client.
pub fn serve(params: &ServiceParams, stop: Arc<AtomicBool>) -> io::Result<()> {
    let sddl = pipe_sddl(&params.user_sid).ok_or_else(|| io::Error::other("malformed user SID in service parameters"))?;
    let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_w` is nul-terminated; the descriptor is freed with
    // LocalFree when serving ends.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl_w.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)?;
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let name: Vec<u16> = PIPE_PATH.encode_utf16().chain(std::iter::once(0)).collect();
    let mut first = true;
    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break Ok(());
        }
        // The first instance insists on being first, so a process that
        // created the name before the service started is noticed rather
        // than silently sharing it.
        let flags = if first { PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE } else { PIPE_ACCESS_DUPLEX };
        // SAFETY: `name` and `attributes` (and the descriptor it points at)
        // outlive the call.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                flags,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                1 << 16,
                1 << 16,
                0,
                Some(&attributes),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            break Err(io::Error::last_os_error());
        }
        first = false;
        // SAFETY: `handle` is a fresh server instance owned here.
        if let Err(e) = unsafe { ConnectNamedPipe(handle, None) } {
            if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                // SAFETY: still owned here.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                continue;
            }
        }
        if stop.load(Ordering::SeqCst) {
            // SAFETY: as above.
            unsafe {
                let _ = CloseHandle(handle);
            }
            break Ok(());
        }
        let allowed = client_image(handle).is_some_and(|image| client_allowed(&image, &params.install_dir));
        if !allowed {
            tracing::warn!("refused a connection from a process other than the installed search process");
            // SAFETY: as above.
            unsafe {
                let _ = CloseHandle(handle);
            }
            continue;
        }
        // SAFETY: `handle` is connected and owned by nothing else; `File`
        // closes it on drop.
        let file = unsafe { File::from_raw_handle(handle.0 as *mut _) };
        let stop = stop.clone();
        let spawned = std::thread::Builder::new().name("indexer-client".into()).spawn(move || {
            if let Err(e) = handle_client(file, &stop) {
                tracing::debug!(error = %e, "client connection ended");
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = ?e, "could not start a client thread");
        }
    };
    // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe {
        let _ = LocalFree(HLOCAL(descriptor.0));
    }
    result
}

/// Unblocks `serve` waiting for a client, so it sees the stop flag.
pub fn wake() {
    let _ = std::fs::OpenOptions::new().read(true).write(true).open(PIPE_PATH);
}

/// Full image path of the process at the other end of `pipe`.
fn client_image(pipe: HANDLE) -> Option<PathBuf> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is a connected server instance; the process handle is
    // closed before returning.
    unsafe {
        GetNamedPipeClientProcessId(pipe, &mut pid).ok()?;
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

/// Whether a client may ask for `volume_guid`: only a volume name exactly
/// as `ntfs_volumes` reported it. The name is opened as SYSTEM, so
/// anything else (a share, a device path) must never reach `CreateFileW`.
pub fn volume_allowed(volume_guid: &str, known: &[String]) -> bool {
    known.iter().any(|k| k == volume_guid)
}

fn known_volumes() -> Vec<String> {
    volume::ntfs_volumes().into_iter().map(|v| v.volume_guid).collect()
}

fn respond(file: &mut File, msg: &IndexerResponse) -> io::Result<()> {
    write_frame(file, msg)
}

/// Whether the client has gone (its end of the pipe is closed).
fn client_gone(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: a zero-byte peek on our own pipe handle.
    unsafe { PeekNamedPipe(HANDLE(file.as_raw_handle() as *mut _), None, 0, None, None, None).is_err() }
}

fn handle_client(mut file: File, stop: &AtomicBool) -> io::Result<()> {
    let v = INDEXER_PROTOCOL_VERSION;
    loop {
        let request = match read_request(&mut file) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => {
                let _ = respond(&mut file, &IndexerResponse::Error { version: v, message: e.to_string() });
                return Err(e);
            }
        };
        let volume = match &request {
            IndexerRequest::Volumes => None,
            IndexerRequest::Enumerate { volume_guid } | IndexerRequest::Tail { volume_guid, .. } => Some(volume_guid.clone()),
        };
        if let Some(guid) = volume {
            if !volume_allowed(&guid, &known_volumes()) {
                tracing::warn!("refused a request for a volume the service did not report");
                respond(&mut file, &IndexerResponse::Error { version: v, message: "unknown volume".into() })?;
                continue;
            }
        }
        match request {
            IndexerRequest::Volumes => {
                respond(&mut file, &IndexerResponse::Volumes { version: v, volumes: volume::ntfs_volumes() })?;
            }
            IndexerRequest::Enumerate { volume_guid } => {
                let mut write_error = None;
                let result = volume::enumerate(&volume_guid, |batch| {
                    if write_error.is_some() {
                        return;
                    }
                    for chunk in batch.chunks(BATCH) {
                        let records = chunk.iter().cloned().map(JournalRecord::Upsert).collect();
                        let msg = IndexerResponse::Records { version: v, volume_guid: volume_guid.clone(), records, next_usn: 0 };
                        if let Err(e) = respond(&mut file, &msg) {
                            write_error = Some(e);
                            return;
                        }
                    }
                });
                if let Some(e) = write_error {
                    return Err(e);
                }
                match result {
                    Ok((journal_id, next_usn)) => {
                        respond(&mut file, &IndexerResponse::EnumerateDone { version: v, volume_guid, journal_id, next_usn })?
                    }
                    Err(e) => respond(&mut file, &IndexerResponse::Error { version: v, message: e.to_string() })?,
                }
            }
            IndexerRequest::Tail { volume_guid, journal_id, from_usn } => {
                // A tail holds its connection until the client goes away or
                // the service stops; clients open one connection per volume.
                let mut write_error = None;
                let result = volume::tail(&volume_guid, journal_id, from_usn, |records, next_usn| {
                    if stop.load(Ordering::SeqCst) {
                        return false;
                    }
                    if records.is_empty() {
                        return !client_gone(&file);
                    }
                    let msg = IndexerResponse::Records { version: v, volume_guid: volume_guid.clone(), records, next_usn };
                    match respond(&mut file, &msg) {
                        Ok(()) => true,
                        Err(e) => {
                            write_error = Some(e);
                            false
                        }
                    }
                });
                if let Some(e) = write_error {
                    return Err(e);
                }
                match result {
                    Ok(volume::TailEnd::JournalReset) => {
                        respond(&mut file, &IndexerResponse::JournalReset { version: v, volume_guid })?;
                    }
                    Ok(volume::TailEnd::Stopped) => return Ok(()),
                    Err(e) => respond(&mut file, &IndexerResponse::Error { version: v, message: e.to_string() })?,
                }
            }
        }
    }
}

/// Reads the service parameters the installer wrote under the service's
/// own registry key (writable only by administrators).
pub fn read_params() -> io::Result<ServiceParams> {
    Ok(ServiceParams {
        install_dir: PathBuf::from(read_param("InstallDir")?),
        user_sid: read_param("UserSid")?,
    })
}

fn read_param(name: &str) -> io::Result<String> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let key: Vec<u16> = r"SYSTEM\CurrentControlSet\Services\GroveShellIndexer\Parameters"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: the strings are nul-terminated; `buf` holds `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return Err(io::Error::other(format!("service parameter {name} is missing")));
    }
    let units = (size as usize / 2).saturating_sub(1).min(buf.len());
    buf.truncate(units);
    Ok(String::from_utf16_lossy(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn only_the_installed_search_process_is_allowed() {
        let dir = Path::new(r"C:\Program Files\GroveShell");
        assert!(client_allowed(Path::new(r"C:\Program Files\GroveShell\groveshell-search.exe"), dir));
        assert!(client_allowed(Path::new(r"c:\program files\groveshell\GROVESHELL-SEARCH.EXE"), dir));
        assert!(!client_allowed(Path::new(r"C:\Program Files\GroveShell\sub\groveshell-search.exe"), dir));
        assert!(!client_allowed(Path::new(r"C:\Program Files\GroveShell\groveshell-ui.exe"), dir));
        assert!(!client_allowed(Path::new(r"C:\evil\groveshell-search.exe"), dir));
        assert!(!client_allowed(Path::new(r"C:\Program Files\GroveShell2\groveshell-search.exe"), dir));
    }

    #[test]
    fn the_pipe_dacl_names_system_and_the_installing_user() {
        assert_eq!(pipe_sddl("S-1-5-21-1-2-3-1001").as_deref(), Some("D:P(A;;GA;;;SY)(A;;GRGW;;;S-1-5-21-1-2-3-1001)"));
    }

    #[test]
    fn only_volumes_the_service_reported_may_be_opened() {
        let known = [r"\\?\Volume{4c1b02c1-d990-11dc-99ae-806e6f6e6963}\".to_string()];
        assert!(volume_allowed(&known[0], &known));
        // Anything else would be opened as SYSTEM: a share (machine-account
        // authentication to a remote host), a device, another volume.
        assert!(!volume_allowed(r"\\host\share", &known));
        assert!(!volume_allowed(r"\\.\PhysicalDrive0", &known));
        assert!(!volume_allowed(r"\\?\Volume{00000000-0000-0000-0000-000000000000}\", &known));
        assert!(!volume_allowed("", &known));
    }

    #[test]
    fn a_malformed_sid_is_refused() {
        assert_eq!(pipe_sddl("S-1-5)(A;;GA;;;WD"), None);
        assert_eq!(pipe_sddl(""), None);
        assert_eq!(pipe_sddl("WD"), None);
    }
}
